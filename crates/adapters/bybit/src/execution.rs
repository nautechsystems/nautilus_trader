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

//! Live execution client implementation for the Bybit adapter.
//!
//! At finalization, the adapter drops out-of-window working reports that conflict with the cached
//! order. Queued private events can still change the cache before live reconciliation applies a
//! retained report.

use std::{
    future::Future,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use futures_util::{
    StreamExt,
    future::{join_all, try_join_all},
    pin_mut,
};
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    config::check_non_empty_field,
    live::runner::get_exec_event_sender,
    messages::execution::{
        BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
        GenerateFillReportsBuilder, GenerateOrderStatusReport, GenerateOrderStatusReports,
        GenerateOrderStatusReportsBuilder, GeneratePositionStatusReports, ModifyOrder,
        QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
    },
    msgbus::{self, InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    datetime::{NANOSECONDS_IN_MILLISECOND, unix_nanos_to_iso8601},
    env::get_or_env_var,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_execution::reconciliation::{
    inferred_reconciliation_trade_ids, is_inferred_reconciliation_trade_id_format,
    should_reconciliation_update,
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControl,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    accounts::AccountAny,
    data::CustomData,
    enums::{OmsType, OrderSide, OrderStatus, OrderType},
    events::{OrderCanceled, OrderDeniedReason, OrderEventAny},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{INFLIGHT_TIMEOUT_REASON, Order, OrderAny, STOP_ORDER_TYPES, TRIGGERABLE_ORDER_TYPES},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Price, Quantity, quantity::QuantityRaw},
};
use ustr::Ustr;

use crate::{
    common::{
        consts::BYBIT_VENUE,
        credential::credential_env_vars,
        enums::{
            BybitAccountType, BybitEnvironment, BybitMarginAction, BybitMarginMode, BybitOrderSide,
            BybitOrderSmpType, BybitOrderStatus, BybitPositionIdx, BybitPositionMode,
            BybitProductType, BybitTpSlMode, resolve_trigger_type,
        },
        instruments::cash_order_price,
        parse::{
            BybitTpSlParams, bybit_rejection_due_post_only, extract_raw_symbol, get_price_str,
            make_hedge_venue_position_id, map_order_type, map_time_in_force, nanos_to_millis,
            order_trigger_params, parse_bybit_tp_sl_params, parse_margin_action,
            resolve_position_idx as resolve_bybit_position_idx, spot_cancel_after_trigger,
            spot_leverage, spot_market_unit, trigger_direction,
        },
        rate_limit::batch_send_limit,
        symbol::BybitSymbol,
    },
    config::BybitExecutionClientConfig,
    data_types::{
        BybitMarginBorrowResult, BybitMarginRepayResult, BybitMarginStatusResult,
        register_bybit_custom_data,
    },
    http::{
        client::BybitHttpClient,
        error::{
            BybitCancelOrderError, BybitHttpError, BybitModifyOrderError, BybitSpotStopRejection,
            BybitSubmitOrderError, is_bybit_ambiguous_order_error_code,
            is_pending_cancel_confirmation,
        },
        models::BybitOrder,
        reconciliation::{
            ReconciliationOrderIdentity, ReportRead, SpotOrderTypeResolver,
            TERMINAL_ORDER_HISTORY_RETENTION, instrument_in_scope,
        },
    },
    repay::repay_blackout_delay,
    websocket::{
        client::{BybitWebSocketClient, ConnectionEpoch},
        dispatch::{
            OrderIdentity, OrderStateSnapshot, PendingAmendOrder, PendingAmendRequest,
            PendingAmendRequests, PendingOperation, WsDispatchState, cache_execution_fee_rates,
            cleanup_terminal, cleanup_terminal_when_ready, dispatch_quote_market_rest_report,
            dispatch_ws_message, drain_pending_fast_executions, ensure_order_events,
            flush_pending_fast_executions, has_pending_fast_execution,
            quote_market_executions_cover, quote_market_fill_matches, record_venue_order_id,
            record_venue_order_id_if_consistent,
        },
        messages::{BybitWsAmendOrderParams, BybitWsCancelOrderParams, BybitWsPlaceOrderParams},
    },
};

const ORDER_EVENTS_PATTERN: &str = "events.order.*";
const MAKER_FEE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Live execution client for Bybit.
#[derive(Debug)]
pub struct BybitExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: BybitExecutionClientConfig,
    emitter: ExecutionEventEmitter,
    http_client: BybitHttpClient,
    ws_private: BybitWebSocketClient,
    ws_trade: BybitWebSocketClient,
    instrument_subscription: Option<InstrumentSubscription>,
    order_events: Option<TypedHandler<OrderEventAny>>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    dispatch_state: Arc<WsDispatchState>,
}

impl BybitExecutionClient {
    /// Creates a new [`BybitExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to initialize.
    pub fn new(
        core: ExecutionClientCore,
        config: BybitExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let (key_var, secret_var) = credential_env_vars(config.environment);
        let api_key = SecretString::from(get_or_env_var(
            config.api_key.clone().map(SecretString::into_inner),
            key_var,
        )?);
        check_non_empty_field(key_var, api_key.expose_secret())?;
        let api_secret = SecretString::from(get_or_env_var(
            config.api_secret.clone().map(SecretString::into_inner),
            secret_var,
        )?);
        check_non_empty_field(secret_var, api_secret.expose_secret())?;
        let (api_key, api_secret) = (api_key.into_inner(), api_secret.into_inner());
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = BybitHttpClient::new_with_env(
            Some(api_key.clone()),
            Some(api_secret.clone()),
            Some(config.http_base_url()),
            config.environment == BybitEnvironment::Demo,
            config.environment == BybitEnvironment::Testnet,
            config.http_timeout_secs,
            config.max_retries,
            config.retry_delay_initial_ms,
            config.retry_delay_max_ms,
            config.recv_window_ms,
            proxy_url.clone(),
        )?;
        http_client.set_use_spot_position_reports(config.use_spot_position_reports);

        let mut ws_private = BybitWebSocketClient::new_private(
            config.environment,
            Some(api_key),
            Some(api_secret),
            Some(config.ws_private_url()),
            config.heartbeat_interval_secs,
            config.transport_backend,
            proxy_url.clone(),
        )
        .with_socket_control(SocketControl::new(
            core.client_id,
            Some(*BYBIT_VENUE),
            "bybit-user-streams",
        ));

        if let Some(secs) = config.auth_timeout_secs {
            ws_private.set_auth_wait_timeout(Duration::from_secs(secs));
        }

        let mut ws_trade = BybitWebSocketClient::new_trade(
            config.environment,
            http_client.clone(),
            Some(config.ws_trade_url()),
            config.heartbeat_interval_secs,
            config.transport_backend,
            proxy_url,
        )
        .with_socket_control(SocketControl::new(
            core.client_id,
            Some(*BYBIT_VENUE),
            "bybit-trading",
        ));

        if let Some(secs) = config.auth_timeout_secs {
            ws_trade.set_auth_wait_timeout(Duration::from_secs(secs));
        }
        ws_trade.set_recv_window_ms(config.recv_window_ms);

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
        let dispatch_state = WsDispatchState::new(config.use_ws_execution_fast);

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            http_client,
            ws_private,
            ws_trade,
            instrument_subscription: None,
            order_events: None,
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
            dispatch_state: Arc::new(dispatch_state),
        })
    }

    fn product_types(&self) -> Vec<BybitProductType> {
        if self.config.product_types.is_empty() {
            vec![BybitProductType::Linear]
        } else {
            self.config.product_types.clone()
        }
    }

    async fn initialize_instruments(
        &self,
        product_types: Vec<BybitProductType>,
    ) -> anyhow::Result<()> {
        for product_type in &product_types {
            let instruments = self
                .http_client
                .request_instruments(*product_type, None, None)
                .await
                .with_context(|| {
                    format!("failed to request Bybit instruments for {product_type:?}")
                })?;

            if instruments.is_empty() {
                log::warn!("No instruments returned for {product_type:?}");
                continue;
            }

            log::debug!("Loaded {} {product_type:?} instruments", instruments.len());
        }

        self.refresh_execution_fee_rates(&product_types).await
    }

    async fn refresh_execution_fee_rates(
        &self,
        product_types: &[BybitProductType],
    ) -> anyhow::Result<()> {
        if self.dispatch_state.fast_execution {
            try_join_all(
                product_types
                    .iter()
                    .map(|&category| self.refresh_fast_execution_fee_rates(category)),
            )
            .await?;
            return Ok(());
        }

        let mut requests = join_all(product_types.iter().map(|&category| {
            let request = self.http_client.initialize_fee_rates(category);
            async move {
                if let Err(e) = request.await {
                    log::warn!("Failed to refresh {category:?} execution fee rates: {e}");
                }
            }
        }));

        if tokio::time::timeout(MAKER_FEE_LOOKUP_TIMEOUT, &mut requests)
            .await
            .is_err()
        {
            log::warn!("Maker fee lookup still pending at startup, using cached rates");

            self.session_tasks.spawn(async move {
                requests.await;
            })?;
        }

        Ok(())
    }

    async fn refresh_fast_execution_fee_rates(
        &self,
        category: BybitProductType,
    ) -> anyhow::Result<()> {
        let fees = match self.http_client.initialize_fee_rates(category).await {
            Ok(fees) => fees,
            Err(e) => {
                anyhow::ensure!(
                    self.dispatch_state.fee_rates.iter().any(|entry| {
                        BybitProductType::from_suffix(entry.key().symbol.as_str()) == Some(category)
                    }),
                    "failed to request {category:?} execution fee rates: {e}"
                );
                log::warn!(
                    "Failed to refresh {category:?} execution fee rates, retaining previous rates: {e}"
                );
                return Ok(());
            }
        };

        self.dispatch_state
            .fee_rates
            .retain(|id, _| BybitProductType::from_suffix(id.symbol.as_str()) != Some(category));

        let cached = cache_execution_fee_rates(
            &self.dispatch_state,
            &self.http_client.instruments_cache.load(),
            category,
            fees,
        );
        log::debug!("Cached {cached} {category:?} execution fee rates");
        Ok(())
    }

    async fn connect_private_websocket(&mut self) -> anyhow::Result<ConnectionEpoch> {
        let epoch = self.ws_private.connect_with_epoch().await?;
        self.ws_private
            .require_authenticated_on(&epoch)
            .await
            .context("failed to authenticate Bybit private WebSocket")?;
        log::debug!("Connected to private WebSocket");

        let account_id = self.core.account_id;
        let instruments = Arc::clone(&self.http_client.instruments_cache);
        let state = Arc::clone(&self.dispatch_state);
        let clock = self.clock;
        let stream = self.ws_private.stream();
        let emitter = self.emitter.clone();

        self.session_tasks.spawn(async move {
            pin_mut!(stream);

            while let Some(message) = stream.next().await {
                dispatch_ws_message(
                    &message,
                    account_id,
                    &instruments.load(),
                    clock,
                    &state,
                    &emitter,
                );
            }
        })?;

        self.ws_private.subscribe_orders().await?;

        if self.config.use_ws_execution_fast {
            self.ws_private.subscribe_executions_fast().await?;
        } else {
            self.ws_private.subscribe_executions().await?;
        }

        self.ws_private.subscribe_positions().await?;
        self.ws_private.subscribe_wallet().await?;
        Ok(epoch)
    }

    async fn connect_trade_websocket(&mut self) -> anyhow::Result<Option<ConnectionEpoch>> {
        if self.config.environment == BybitEnvironment::Demo {
            log::info!("Demo mode: Trade WebSocket not available, orders use HTTP REST API");
            return Ok(None);
        }

        let epoch = self.ws_trade.connect_with_epoch().await?;
        self.ws_trade
            .require_authenticated_on(&epoch)
            .await
            .context("failed to authenticate Bybit trade WebSocket")?;
        log::debug!("Connected to trade WebSocket");

        let account_id = self.core.account_id;
        let instruments = Arc::clone(&self.http_client.instruments_cache);
        let state = Arc::clone(&self.dispatch_state);
        let clock = self.clock;
        let stream = self.ws_trade.stream();
        let emitter = self.emitter.clone();

        self.session_tasks.spawn(async move {
            pin_mut!(stream);

            while let Some(message) = stream.next().await {
                dispatch_ws_message(
                    &message,
                    account_id,
                    &instruments.load(),
                    clock,
                    &state,
                    &emitter,
                );
            }
        })?;

        Ok(Some(epoch))
    }

    fn update_account_state(&self) {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();

        self.spawn_task("query_account", async move {
            let account_state = http_client
                .request_account_state(BybitAccountType::Unified, account_id)
                .await
                .context("failed to request Bybit account state")?;
            emitter.send_account_state(account_state);
            Ok(())
        });
    }

    fn borrow_spot_margin(&self, coin: Option<String>, amount: Option<String>, amount_given: bool) {
        let Some(coin) = coin else {
            log::error!("Borrow action requires 'coin' param");
            return;
        };

        let quantity = match Self::margin_quantity(&coin, amount.as_deref(), amount_given) {
            Ok(quantity) => quantity,
            Err(message) => {
                log::error!("{message}");
                let ts_now = self.clock.get_time_ns();

                let result = BybitMarginBorrowResult::new(
                    coin,
                    amount.unwrap_or_default(),
                    false,
                    message.to_string(),
                    ts_now,
                    ts_now,
                );
                self.emitter
                    .send_custom_data(CustomData::from_arc(Arc::new(result)));
                return;
            }
        };

        let amount_str = quantity.to_string();

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        self.spawn_task("borrow_spot", async move {
            let ts_now = clock.get_time_ns();

            let (success, message) = match http_client.borrow_spot(&coin, quantity).await {
                Ok(_) => {
                    log::info!("Borrowed {quantity} {coin}");
                    (true, String::new())
                }
                Err(e) => {
                    let message = format!("{e}");
                    log::error!("Borrow failed: {message}");
                    (false, message)
                }
            };

            let result =
                BybitMarginBorrowResult::new(coin, amount_str, success, message, ts_now, ts_now);
            emitter.send_custom_data(CustomData::from_arc(Arc::new(result)));
            Ok(())
        });
    }

    fn repay_spot_margin(&self, coin: Option<String>, amount: Option<String>, amount_given: bool) {
        let Some(coin) = coin else {
            log::error!("Repay action requires 'coin' param");
            return;
        };

        // A missing amount repays the whole outstanding borrow; a present amount that is
        // not a string or number must fail instead of becoming a repay-all.
        let quantity = match amount.as_deref() {
            Some(amount_str) => match Self::margin_quantity(&coin, Some(amount_str), true) {
                Ok(quantity) => Some(quantity),
                Err(message) => {
                    log::error!("{message}");
                    let ts_now = self.clock.get_time_ns();

                    let result = BybitMarginRepayResult::new(
                        coin,
                        amount,
                        false,
                        "FAIL".to_string(),
                        message.to_string(),
                        ts_now,
                        ts_now,
                    );
                    self.emitter
                        .send_custom_data(CustomData::from_arc(Arc::new(result)));
                    return;
                }
            },
            None if amount_given => {
                let message = format!("invalid 'amount' for {coin}, was not a string or number");
                log::error!("{message}");
                let ts_now = self.clock.get_time_ns();

                let result = BybitMarginRepayResult::new(
                    coin,
                    None,
                    false,
                    "FAIL".to_string(),
                    message,
                    ts_now,
                    ts_now,
                );
                self.emitter
                    .send_custom_data(CustomData::from_arc(Arc::new(result)));
                return;
            }
            None => None,
        };

        let amount_str = quantity.map(|quantity| quantity.to_string());

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        self.spawn_task("repay_spot", async move {
            // Manual repayment uses no-convert repayment, so a balance shortfall fails
            // instead of spending other assets, and only the repay endpoints are blocked
            // by the hourly interest-calculation window. The check runs in the task
            // directly before the request; throttling after the check can still
            // carry a request into the window, which the docs disclose as a venue error.
            let now_ns = clock.get_time_ns();

            if let Some(result) =
                Self::repay_blackout_rejection(&coin, amount_str.as_deref(), now_ns)
            {
                log::warn!("Deferring manual repay: {}", result.message);
                emitter.send_custom_data(CustomData::from_arc(Arc::new(result)));
                return Ok(());
            }

            let ts_now = clock.get_time_ns();

            let (success, result_status, message) =
                match http_client.repay_spot_borrow(&coin, quantity).await {
                    Ok(response) => {
                        let status = response.result.result_status;
                        log::info!(
                            "Repaid {} {coin} (result status {status})",
                            amount_str.as_deref().unwrap_or("all"),
                        );
                        (true, status.to_string(), String::new())
                    }
                    Err(e) => {
                        let message = format!("{e}");
                        log::error!("Repay failed: {message}");
                        (false, "FAIL".to_string(), message)
                    }
                };

            let result = BybitMarginRepayResult::new(
                coin,
                amount_str,
                success,
                result_status,
                message,
                ts_now,
                ts_now,
            );
            emitter.send_custom_data(CustomData::from_arc(Arc::new(result)));
            Ok(())
        });
    }

    fn query_spot_borrow_amount(&self, coin: Option<String>) {
        let Some(coin) = coin else {
            log::error!("Get borrow amount action requires 'coin' param");
            return;
        };

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("get_spot_borrow_amount", async move {
            let borrow_amount = http_client
                .get_spot_borrow_amount(&coin)
                .await
                .with_context(|| format!("failed to query borrow amount for {coin}"))?;
            let ts_now = clock.get_time_ns();
            log::info!("Borrow amount for {coin}: {borrow_amount}");
            let result =
                BybitMarginStatusResult::new(coin, borrow_amount.to_string(), ts_now, ts_now);
            emitter.send_custom_data(CustomData::from_arc(Arc::new(result)));
            Ok(())
        });
    }

    fn margin_quantity(
        coin: &str,
        amount: Option<&str>,
        amount_given: bool,
    ) -> anyhow::Result<Quantity> {
        let Some(amount) = amount else {
            if amount_given {
                anyhow::bail!("invalid 'amount' for {coin}, was not a string or number");
            }

            anyhow::bail!("Borrow action requires an 'amount' param for {coin}");
        };

        let quantity = Quantity::from_str(amount)
            .map_err(|e| anyhow::anyhow!("invalid 'amount' for {coin}: '{amount}', was {e}"))?;
        anyhow::ensure!(
            quantity.as_decimal() > rust_decimal::Decimal::ZERO,
            "invalid 'amount' for {coin}: '{amount}', was not a positive value",
        );
        Ok(quantity)
    }

    /// Builds the failed result for a manual repay inside Bybit's hourly blackout,
    /// or `None` when repayment is allowed.
    #[must_use]
    fn repay_blackout_rejection(
        coin: &str,
        amount: Option<&str>,
        now_ns: UnixNanos,
    ) -> Option<BybitMarginRepayResult> {
        let wait = repay_blackout_delay(now_ns)?;
        let retry_ns = now_ns + DurationNanos::new(wait.as_nanos() as u64);
        let message = format!(
            "Bybit repay blackout window (mm:04:00-mm:05:30 UTC); retry after {}",
            unix_nanos_to_iso8601(retry_ns),
        );
        Some(BybitMarginRepayResult::new(
            coin.to_string(),
            amount.map(str::to_string),
            false,
            "FAIL".to_string(),
            message,
            now_ns,
            now_ns,
        ))
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F) -> bool
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::warn!("{description} failed: {e:?}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping Bybit {description} after shutdown began: {e}");
            return false;
        }

        true
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.begin_shutdown();
    }

    fn abort_session_tasks(&self) {
        self.session_tasks.begin_shutdown();
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Bybit execution tasks: {e}"))?;
        Ok(())
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| {
                anyhow::anyhow!("Failed to terminate Bybit execution session tasks: {e}")
            })?;
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.abort_session_tasks();
        self.abort_pending_tasks();
        self.http_client.cancel_all_requests();
        self.ws_private.begin_shutdown();
        self.ws_trade.begin_shutdown();

        if let Err(e) = self.ws_private.close().await {
            self.shutdown_errors
                .push(format!("private WebSocket shutdown failed: {e}"));
        }

        if let Err(e) = self.ws_trade.close().await {
            self.shutdown_errors
                .push(format!("trade WebSocket shutdown failed: {e}"));
        }
        self.dispatch_state.clear_repay_sender();

        if let Err(e) = self.await_session_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.await_pending_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        if self.dispatch_state.fast_execution {
            flush_pending_fast_executions(
                &self.http_client.instruments_cache.load(),
                self.core.account_id,
                self.clock.get_time_ns(),
                &self.dispatch_state,
                &self.emitter,
            );
        }

        self.core.clear_session_established();

        if self.shutdown_errors.is_empty() {
            *self.dispatch_state.pending_amend_requests.lock() = PendingAmendRequests::default();
            Ok(())
        } else {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Bybit execution shutdown failed: {}", errors.join("; "))
        }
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

    fn get_product_type_for_instrument(&self, instrument_id: InstrumentId) -> BybitProductType {
        BybitProductType::from_suffix(instrument_id.symbol.as_str()).unwrap_or_else(|| {
            log::warn!("No product-type suffix on {instrument_id}, defaulting to Linear");
            BybitProductType::Linear
        })
    }

    fn report_product_types(&self, instrument_id: Option<InstrumentId>) -> Vec<BybitProductType> {
        instrument_id.map_or_else(
            || self.product_types(),
            |id| vec![self.get_product_type_for_instrument(id)],
        )
    }

    const fn provides_bulk_position_coverage_for_product_type(
        product_type: BybitProductType,
    ) -> bool {
        !matches!(product_type, BybitProductType::Spot)
    }

    fn resolve_position_idx(
        &self,
        instrument_id: InstrumentId,
        order_side: BybitOrderSide,
        is_reduce_only: bool,
        manual_override: Option<BybitPositionIdx>,
    ) -> Option<BybitPositionIdx> {
        let product_type = self.get_product_type_for_instrument(instrument_id);

        if !matches!(
            product_type,
            BybitProductType::Linear | BybitProductType::Inverse
        ) {
            return None;
        }
        let mode = self
            .config
            .position_mode
            .as_ref()
            .and_then(|map| map.get(instrument_id.symbol.as_str()).copied());
        resolve_bybit_position_idx(mode, order_side, is_reduce_only, manual_override)
    }

    fn resolve_smp_type(
        &self,
        manual_override: Option<BybitOrderSmpType>,
    ) -> Option<BybitOrderSmpType> {
        manual_override.or(self.config.smp_type)
    }

    async fn apply_account_configuration(&self) -> anyhow::Result<()> {
        self.apply_margin_mode_setting().await?;
        let margin_mode = self.read_margin_mode().await?;
        self.apply_leverages_setting(margin_mode).await;
        self.apply_position_modes_setting().await;
        Ok(())
    }

    async fn read_margin_mode(&self) -> anyhow::Result<BybitMarginMode> {
        let effective = self
            .http_client
            .get_account_info()
            .await
            .context("failed to read Bybit account margin mode")
            .inspect_err(|e| log::error!("{e}"))?
            .result
            .margin_mode;

        log::info!("Effective Bybit account margin mode: {effective}");

        if let Some(configured) = self.config.margin_mode
            && configured != effective
        {
            let e = anyhow::anyhow!(
                "Bybit account margin mode {effective} differs from configured mode {configured}"
            );
            log::error!("{e}");
            return Err(e);
        }

        Ok(effective)
    }

    async fn apply_leverages_setting(&self, margin_mode: BybitMarginMode) {
        let Some(leverages) = &self.config.futures_leverages else {
            return;
        };

        if leverages.is_empty() {
            return;
        }

        if margin_mode == BybitMarginMode::PortfolioMargin {
            log::warn!("Skipping Bybit futures_leverages in {margin_mode} mode");
            return;
        }

        for (symbol_str, leverage) in leverages {
            self.apply_leverage_entry(symbol_str, *leverage).await;
        }
    }

    async fn apply_leverage_entry(&self, symbol_str: &str, leverage: u32) {
        let Some(symbol) = Self::parse_derivative_symbol(symbol_str) else {
            return;
        };
        let lev = leverage.to_string();
        let result = self
            .http_client
            .set_leverage(symbol.product_type(), symbol.raw_symbol(), &lev, &lev)
            .await;

        match result {
            Ok(_) => log::info!("Set leverage for {symbol_str} to {leverage}"),
            Err(e) if Self::is_unchanged_error(&e, "110043") => {
                log::debug!("Leverage already set for {symbol_str} to {leverage}");
            }
            Err(e) => log::error!("Failed to set leverage for {symbol_str}: {e}"),
        }
    }

    async fn apply_position_modes_setting(&self) {
        let Some(modes) = &self.config.position_mode else {
            return;
        };

        for (symbol_str, mode) in modes {
            self.apply_position_mode_entry(symbol_str, *mode).await;
        }
    }

    async fn apply_position_mode_entry(&self, symbol_str: &str, mode: BybitPositionMode) {
        let Some(symbol) = Self::parse_derivative_symbol(symbol_str) else {
            return;
        };
        let result = self
            .http_client
            .switch_mode(
                symbol.product_type(),
                mode,
                Some(symbol.raw_symbol().to_string()),
                None,
            )
            .await;

        match result {
            Ok(_) => log::info!("Set symbol `{symbol_str}` position mode to `{mode:?}`"),
            Err(e) if Self::is_unchanged_error(&e, "110025") => {
                log::debug!("Symbol `{symbol_str}` position mode already set to `{mode:?}`");
            }
            Err(e) => log::error!("Failed to set position mode for {symbol_str}: {e}"),
        }
    }

    async fn apply_margin_mode_setting(&self) -> anyhow::Result<()> {
        let Some(margin_mode) = self.config.margin_mode else {
            return Ok(());
        };

        self.http_client
            .set_margin_mode(margin_mode)
            .await
            .map_err(|e| match e {
                BybitHttpError::BybitError { .. } => e.into(),
                _ => anyhow::Error::from(e).context("failed to set margin mode"),
            })?;

        Ok(())
    }

    fn parse_derivative_symbol(symbol_str: &str) -> Option<BybitSymbol> {
        let symbol = match BybitSymbol::new(symbol_str) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("Failed to parse symbol {symbol_str}: {e}");
                return None;
            }
        };
        matches!(
            symbol.product_type(),
            BybitProductType::Linear | BybitProductType::Inverse
        )
        .then_some(symbol)
    }

    fn is_unchanged_error<E: std::fmt::Display>(err: &E, code: &str) -> bool {
        let msg = err.to_string().to_lowercase();
        if msg.contains("not been modified") {
            return true;
        }
        !code.is_empty() && msg.contains(code)
    }

    fn validate_submit_params(
        &self,
        order: &OrderAny,
        product_type: BybitProductType,
        tp_sl: &BybitTpSlParams,
    ) -> Result<(), OrderDeniedReason> {
        Self::validate_bbo_params(order, product_type, tp_sl).map_err(|e| {
            OrderDeniedReason::ValidationFailed {
                detail: e.to_string(),
            }
        })?;

        let price = cash_order_price(order.price(), tp_sl.order_iv.as_deref());
        self.http_client
            .validate_order_price(product_type, order.instrument_id(), price)
            .map_err(|e| OrderDeniedReason::ValidationFailed {
                detail: format!("{e:#}"),
            })
    }

    fn validate_bbo_params(
        order: &OrderAny,
        product_type: BybitProductType,
        tp_sl: &BybitTpSlParams,
    ) -> anyhow::Result<()> {
        if !tp_sl.has_bbo() {
            return Ok(());
        }

        anyhow::ensure!(
            matches!(
                product_type,
                BybitProductType::Linear | BybitProductType::Inverse
            ),
            "`bbo_side_type` and `bbo_level` are only supported for Bybit linear and inverse products"
        );

        let order_type = order.order_type();
        anyhow::ensure!(
            matches!(
                order_type,
                OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
            ),
            "`bbo_side_type` and `bbo_level` are not supported for order type {order_type:?}"
        );

        Ok(())
    }

    fn build_ws_place_params(
        order: &OrderAny,
        product_type: BybitProductType,
        raw_symbol: &str,
        tp_sl: &BybitTpSlParams,
        position_idx: Option<BybitPositionIdx>,
        smp_type: Option<BybitOrderSmpType>,
    ) -> anyhow::Result<BybitWsPlaceOrderParams> {
        let bybit_side = BybitOrderSide::from(order.order_side());
        let (bybit_order_type, is_conditional) = map_order_type(order.order_type())?;
        let time_in_force = map_time_in_force(
            bybit_order_type,
            Some(order.time_in_force()),
            Some(order.is_post_only()),
        )
        .map_err(OrderDeniedReason::UnsupportedTimeInForce)?;
        let has_tp_sl = tp_sl.has_tp_sl();
        let (order_filter, trigger_dir) = order_trigger_params(
            product_type,
            order.order_type(),
            order.order_side(),
            is_conditional,
        );

        Ok(BybitWsPlaceOrderParams {
            category: product_type,
            symbol: Ustr::from(raw_symbol),
            side: bybit_side,
            order_type: bybit_order_type,
            qty: order.quantity().to_string(),
            is_leverage: spot_leverage(product_type, tp_sl.is_leverage),
            market_unit: spot_market_unit(
                product_type,
                bybit_order_type,
                order.is_quote_quantity(),
            ),
            price: if tp_sl.has_bbo() {
                None
            } else {
                order.price().map(|p: Price| p.to_string())
            },
            time_in_force,
            order_link_id: Some(order.client_order_id().to_string()),
            reduce_only: if order.is_reduce_only() {
                Some(true)
            } else {
                None
            },
            close_on_trigger: tp_sl.close_on_trigger,
            trigger_price: order.trigger_price().map(|p: Price| p.to_string()),
            trigger_by: trigger_dir.map(|_| resolve_trigger_type(order.trigger_type())),
            trigger_direction: trigger_dir.map(|d| d as i32),
            tpsl_mode: tp_sl.tpsl_mode.or(has_tp_sl.then_some(BybitTpSlMode::Full)),
            take_profit: tp_sl.take_profit.map(|p| p.to_string()),
            stop_loss: tp_sl.stop_loss.map(|p| p.to_string()),
            tp_trigger_by: tp_sl.tp_trigger_by.or(tp_sl
                .take_profit
                .map(|_| resolve_trigger_type(order.trigger_type()))),
            sl_trigger_by: tp_sl.sl_trigger_by.or(tp_sl
                .stop_loss
                .map(|_| resolve_trigger_type(order.trigger_type()))),
            sl_trigger_price: tp_sl.sl_trigger_price.clone(),
            tp_trigger_price: tp_sl.tp_trigger_price.clone(),
            sl_order_type: tp_sl.sl_order_type,
            tp_order_type: tp_sl.tp_order_type,
            sl_limit_price: tp_sl.sl_limit_price.clone(),
            tp_limit_price: tp_sl.tp_limit_price.clone(),
            order_iv: tp_sl.order_iv.clone(),
            smp_type,
            mmp: tp_sl.mmp,
            position_idx,
            bbo_side_type: tp_sl.bbo_side_type,
            bbo_level: tp_sl.bbo_level.clone(),
            order_filter,
        })
    }

    fn build_ws_amend_params(
        cmd: &ModifyOrder,
        product_type: BybitProductType,
        raw_symbol: &str,
    ) -> Result<BybitWsAmendOrderParams, String> {
        let order_iv = if let Some(params) = cmd.params.as_ref()
            && let Some(value) = params.get("order_iv")
        {
            Some(get_price_str(params, "order_iv").ok_or_else(|| {
                format!("invalid type for 'order_iv': {value}, expected string or number")
            })?)
        } else {
            None
        };

        Ok(BybitWsAmendOrderParams {
            category: product_type,
            symbol: Ustr::from(raw_symbol),
            order_id: cmd.venue_order_id.map(|v| v.to_string()),
            order_link_id: Some(cmd.client_order_id.to_string()),
            qty: cmd.quantity.map(|q| q.to_string()),
            price: cmd.price.map(|p| p.to_string()),
            trigger_price: cmd.trigger_price.map(|p| p.to_string()),
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            order_iv,
        })
    }
}

fn submit_rejection_reason(error: &anyhow::Error) -> Option<&str> {
    if let Some(submit_error) = error.downcast_ref::<BybitSubmitOrderError>() {
        return match submit_error {
            BybitSubmitOrderError::NotSent { reason }
            | BybitSubmitOrderError::Rejected { reason } => Some(reason.as_str()),
            BybitSubmitOrderError::MissingOrderId
            | BybitSubmitOrderError::PostSubmitLookup { .. } => None,
        };
    }

    for cause in error.chain() {
        if let Some(BybitHttpError::BybitError {
            error_code,
            message,
        }) = cause.downcast_ref()
            && !http_order_error_is_ambiguous(*error_code)
        {
            return Some(message.as_str());
        }
    }
    None
}

fn has_terminal_confirmation(state: &WsDispatchState, client_order_id: ClientOrderId) -> bool {
    state.order_was_terminal(client_order_id)
        || state
            .terminal_order_quantities
            .contains_key(&client_order_id)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single and list submissions share the tracked order context"
)]
fn emit_submit_rejection(
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    ts_event: UnixNanos,
    error: &anyhow::Error,
    reason: &str,
    command_id: UUID4,
) {
    if let Some(stop) = error.downcast_ref::<BybitSpotStopRejection>() {
        let _guard = state.lock_order_lifecycle();

        if has_terminal_confirmation(state, client_order_id) {
            return;
        }

        if spot_cancel_after_trigger(stop.status, Quantity::default())
            && let Some(identity) = state.order_identities.get(&client_order_id)
        {
            ensure_order_events(
                client_order_id,
                account_id,
                stop.venue_order_id,
                &identity,
                true,
                ts_event,
                state,
                emitter,
            );
        }

        cleanup_terminal(client_order_id, state);
    } else {
        state.cleanup_rejected_order(client_order_id);
    }

    emitter.emit_order_rejected_event(
        strategy_id,
        instrument_id,
        client_order_id,
        reason,
        ts_event,
        bybit_rejection_due_post_only(reason),
        Some(command_id),
    );
}

impl BybitExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http_client = self.http_client.clone();
        let product_types = self.product_types();
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&http_client, &product_types, instrument);
            }),
        ));
    }

    fn subscribe_order_events(&mut self) {
        if self.order_events.is_some() {
            return;
        }

        let state = Arc::downgrade(&self.dispatch_state);
        let core = self.core.clone();

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            let reconciliation = match event {
                OrderEventAny::Accepted(e) => e.reconciliation,
                OrderEventAny::Triggered(e) => e.reconciliation,
                OrderEventAny::Filled(e) => e.reconciliation,
                OrderEventAny::Updated(e) => e.reconciliation,
                _ => return,
            };

            if reconciliation
                && event.account_id() == Some(core.account_id)
                && BybitProductType::from_suffix(event.instrument_id().symbol.as_str())
                    == Some(BybitProductType::Spot)
                && let Some(state) = state.upgrade()
            {
                let bound_venue = if let OrderEventAny::Accepted(accepted) = event {
                    let cache = core.cache();
                    cache
                        .order(&accepted.client_order_id)
                        .and_then(|order| SpotOrderIdentity::from_cache(&core, &cache, &order))
                        .filter(|identity| {
                            identity.instrument_id == accepted.instrument_id
                                && identity.venue_order_id == accepted.venue_order_id
                        })
                        .map(|identity| identity.venue_order_id)
                } else {
                    None
                };

                state.observe_reconciled_spot_stop(event, bound_venue);
            }
        });

        msgbus::subscribe_order_events(ORDER_EVENTS_PATTERN.into(), handler.clone(), Some(100));
        self.order_events = Some(handler);
    }

    fn unsubscribe_order_events(&mut self) {
        if let Some(handler) = self.order_events.take() {
            msgbus::unsubscribe_order_events(ORDER_EVENTS_PATTERN.into(), &handler);
        }
    }

    fn register_batch_amend_requests(
        &self,
        modifies: &[ModifyOrder],
        params: &[BybitWsAmendOrderParams],
        req_ids: &[String],
        chunk_limit: usize,
        option_price_instrument: Option<InstrumentId>,
    ) -> Vec<PendingAmendOrder> {
        let _guard = self.dispatch_state.lock_order_lifecycle();
        let orders: Vec<_> = modifies
            .iter()
            .map(|order| self.pending_amend_order(order))
            .collect();
        let mut pending = self.dispatch_state.pending_amend_requests.lock();
        let chunks = orders.chunks(chunk_limit).zip(params.chunks(chunk_limit));
        for (req_id, (orders, params)) in req_ids.iter().zip(chunks) {
            let option_price_claimed = option_price_instrument.is_some()
                && params.iter().any(|entry| entry.price.is_some());
            pending.insert(
                req_id,
                PendingAmendRequest {
                    orders: orders.to_vec(),
                    batch: true,
                    option_price_claimed,
                },
            );
        }

        orders
    }

    fn pending_amend_order(&self, command: &ModifyOrder) -> PendingAmendOrder {
        let cache = self.core.cache();
        let client_order_id = &command.client_order_id;

        let order = cache.order(client_order_id).filter(|order| {
            cache
                .client_id(client_order_id)
                .is_none_or(|id| *id == self.core.client_id)
                && order.account_id() == Some(self.core.account_id)
                && order.trader_id() == self.core.trader_id
                && order.trader_id() == command.trader_id
                && order.instrument_id() == command.instrument_id
        });

        let owner_strategy_id = order
            .as_ref()
            .filter(|order| Self::owns_amend_command(order, command))
            .map(|order| order.strategy_id());

        let bound_venue_order_id = order
            .and_then(|order| order.venue_order_id())
            .filter(|id| {
                cache.venue_order_id(client_order_id) == Some(id)
                    && cache.client_order_id(id) == Some(client_order_id)
            })
            .or_else(|| {
                self.dispatch_state
                    .order_venue_ids
                    .get(client_order_id)
                    .map(|id| *id)
            });

        PendingAmendOrder::new(command, owner_strategy_id, bound_venue_order_id)
    }

    fn owns_amend_command(order: &OrderAny, command: &ModifyOrder) -> bool {
        // A pending update records command origin before routing. Its status can change before send.
        let originating_event = order.events_ref().iter().rev().find(|event| {
            event.causation_id() == Some(command.command_id)
                && !matches!(event, OrderEventAny::ModifyRejected(rejected)
                    if rejected.reconciliation && rejected.reason.as_str() == INFLIGHT_TIMEOUT_REASON)
        });

        matches!(originating_event, Some(OrderEventAny::PendingUpdate(pending))
            if !pending.reconciliation
                && pending.quantity.is_none_or(|quantity| Some(quantity) == command.quantity))
    }

    fn apply_instrument(
        http_client: &BybitHttpClient,
        product_types: &[BybitProductType],
        instrument: &InstrumentAny,
    ) {
        let id = instrument.id();
        if id.venue != *BYBIT_VENUE
            || BybitProductType::from_suffix(id.symbol.as_str())
                .is_none_or(|product_type| !product_types.contains(&product_type))
        {
            return;
        }

        http_client.cache_execution_instrument(instrument);
    }
}

#[async_trait(?Send)]
impl ExecutionClient for BybitExecutionClient {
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
        *BYBIT_VENUE
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(&self.http_client, &self.product_types(), &instrument);
    }

    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        // Resolve the suffix directly rather than through `get_product_type_for_instrument`, whose
        // Linear fallback would claim coverage for an identifier this adapter cannot classify. A
        // recognized derivative suffix is still uncovered when its product type is unconfigured,
        // since the bulk loop only queries `product_types()`.
        let Some(product_type) = BybitProductType::from_suffix(instrument_id.symbol.as_str())
        else {
            return false;
        };

        instrument_id.venue == *BYBIT_VENUE
            && instrument_in_scope(instrument_id, self.config.load_ids.as_deref())
            && self.product_types().contains(&product_type)
            && Self::provides_bulk_position_coverage_for_product_type(product_type)
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.session_established()
            && self.pending_tasks.is_open()
            && self.session_tasks.is_open()
        {
            return Ok(());
        }

        // Margin results publish as custom data, which streaming and catalog writers
        // can only serialize once the types are registered.
        register_bybit_custom_data();

        if !self.pending_tasks.is_open() || !self.session_tasks.is_open() {
            self.teardown_partial_connect().await?;
        }

        if !self.pending_tasks.is_open() {
            self.await_pending_tasks().await?;
            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Bybit task generation: {e}"))?;
        }

        if !self.session_tasks.is_open() {
            self.await_session_tasks().await?;
            self.session_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Bybit session generation: {e}"))?;
        }
        let http_client = self.http_client.clone();
        let ws_private = self.ws_private.clone();
        let ws_trade = self.ws_trade.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                http_client.cancel_all_requests();
                ws_private.begin_shutdown();
                ws_trade.begin_shutdown();
            });

        let connect_result: anyhow::Result<()> = async {
            // Reset after a prior disconnect so REST calls are not short-circuited
            self.http_client.reset_cancellation_token();

            let product_types = self.product_types();
            if product_types.contains(&BybitProductType::Spot) {
                restore_quote_market_orders(
                    &self.core,
                    &self.dispatch_state,
                    self.config.load_ids.as_deref(),
                )?;
            }

            self.initialize_instruments(product_types).await?;

            self.ws_private.set_account_id(self.core.account_id);
            self.ws_trade.set_account_id(self.core.account_id);

            if self.config.auto_repay_spot_borrows {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                self.dispatch_state.set_repay_sender(tx);

                let http_client = self.http_client.clone();
                let clock = self.clock;
                self.session_tasks.spawn(async move {
                    crate::repay::run_spot_repay_consumer(rx, http_client, clock).await;
                })?;
            }

            let private_epoch = self.connect_private_websocket().await?;
            let trade_epoch = self.connect_trade_websocket().await?;

            self.apply_account_configuration().await?;

            let account_state = self
                .http_client
                .request_account_state(BybitAccountType::Unified, self.core.account_id)
                .await
                .context("failed to request Bybit account state")?;

            if !account_state.balances.is_empty() {
                log::debug!(
                    "Received account state with {} balance(s)",
                    account_state.balances.len()
                );
            }
            self.emitter.send_account_state(account_state);

            self.await_account_registered(30.0).await?;

            anyhow::ensure!(
                self.ws_private.is_authenticated_on(&private_epoch),
                "Bybit private WebSocket unavailable at startup completion",
            );
            anyhow::ensure!(
                trade_epoch
                    .as_ref()
                    .is_none_or(|epoch| self.ws_trade.is_authenticated_on(epoch)),
                "Bybit trade WebSocket unavailable at startup completion",
            );

            Ok(())
        }
        .await;

        if let Err(e) = connect_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!("Bybit startup teardown failed: {teardown_error}")));
            }
            return Err(e);
        }

        setup_guard.disarm();
        self.subscribe_order_events();
        self.core.set_session_established();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.unsubscribe_order_events();
        self.teardown_partial_connect().await?;
        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn query_account(&self, cmd: QueryAccount) -> anyhow::Result<()> {
        let params = cmd.params.as_ref();

        let action = params
            .and_then(|params| params.get_str("action"))
            .and_then(parse_margin_action);

        let Some(action) = action else {
            if let Some(action_str) = params.and_then(|params| params.get_str("action")) {
                log::warn!("Unknown query_account action: {action_str}");
            }

            self.update_account_state();
            return Ok(());
        };

        let coin = params
            .and_then(|params| params.get_str("coin"))
            .map(String::from);
        let amount_given = params.is_some_and(|params| params.contains_key("amount"));
        let amount = params.and_then(|params| get_price_str(params, "amount"));
        match action {
            BybitMarginAction::Borrow => self.borrow_spot_margin(coin, amount, amount_given),
            BybitMarginAction::Repay => self.repay_spot_margin(coin, amount, amount_given),
            BybitMarginAction::GetBorrowAmount => self.query_spot_borrow_amount(coin),
        }

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        let account_id = self.core.account_id;
        let strategy_id = cmd.strategy_id;
        let state = Arc::clone(&self.dispatch_state);
        let instruments = Arc::clone(&self.http_client.instruments_cache);
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let spot_orders = SpotOrderIdentities::for_order(
            &self.core,
            &state,
            Some(product_type),
            Some(client_order_id),
            venue_order_id,
        );

        self.spawn_task("query_order", async move {
            let resolve = |order: &BybitOrder, account, instrument| {
                spot_orders.resolve_tracked(&state, order, account, instrument)
            };

            match http_client
                .query_order_with_status(
                    account_id,
                    product_type,
                    instrument_id,
                    Some(client_order_id),
                    venue_order_id,
                    None,
                    Some(&resolve),
                )
                .await
            {
                Ok(Some((mut report, _, classified_locally))) => {
                    if classified_locally {
                        state.discard_older_report_terms(&mut report)?;
                    }

                    let recovered = collect_quote_market_executions(&http_client, &state, &report).await?;
                    if !dispatch_quote_market_rest_report(&report, recovered, &instruments.load(), &state, &emitter) {
                        return Ok(());
                    }

                    if state.fast_execution {
                        {
                            let _guard = state.lock_order_lifecycle();
                            let recoverable = !report.order_status.is_closed()
                                || has_pending_fast_execution(report.venue_order_id, &state);

                            if recoverable
                                && let Some(client_order_id) = report.client_order_id
                                && !state.order_was_terminal(client_order_id)
                                && let Some(order_side) = report.order_side
                            {
                                let identity = OrderIdentity {
                                    instrument_id: report.instrument_id,
                                    strategy_id,
                                    order_side,
                                    order_type: report.order_type,
                                    venue_position_id: report.venue_position_id,
                                };

                                state.order_identities.entry(client_order_id).or_insert(identity);
                            }
                        }

                        cache_reconciliation_order_identity(
                            account_id,
                            None,
                            &state,
                            &report,
                            classified_locally,
                            &instruments.load(),
                            &emitter,
                        )?;
                    }

                    emitter.send_order_status_report(report);
                }
                Ok(None) => {
                    log::warn!("Order not found: client_order_id={client_order_id}, venue_order_id={venue_order_id:?}");
                }
                Err(e) => {
                    log::warn!("Failed to query order: {e}");
                }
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
        self.subscribe_order_events();

        if self.core.is_started() {
            return Ok(());
        }

        let sender = get_exec_event_sender();
        self.emitter.set_sender(sender);
        self.core.set_started();

        log::info!(
            "Started: client_id={}, account_id={}, account_type={:?}, product_types={:?}, environment={:?}, proxy_url={:?}",
            self.core.client_id,
            self.core.account_id,
            self.core.account_type,
            self.config.product_types,
            self.config.environment,
            self.config.proxy_url,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        self.unsubscribe_order_events();

        let was_active = self.core.is_started() || self.core.session_established();

        self.core.set_stopped();
        self.core.clear_session_established();

        self.abort_session_tasks();
        self.abort_pending_tasks();
        self.http_client.cancel_all_requests();
        self.ws_private.begin_shutdown();
        self.ws_trade.begin_shutdown();

        if was_active {
            log::info!("Stopped: client_id={}", self.core.client_id);
        }

        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.stop()
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let http_client = self.http_client.clone();
        let core = self.core.clone();
        let account_id = core.account_id;
        let state = Arc::clone(&self.dispatch_state);
        let collection_state = Arc::clone(&state);
        let instruments = Arc::clone(&self.http_client.instruments_cache);
        let emitter = self.emitter.clone();

        let instrument = cmd.instrument_id.map(|instrument_id| {
            (
                instrument_id,
                self.get_product_type_for_instrument(instrument_id),
            )
        });

        let load_ids = self.config.load_ids.clone();
        let command = cmd.clone();
        let clock = self.clock;

        let spot_orders = Arc::new(SpotOrderIdentities::for_order(
            &core,
            &state,
            instrument.map(|(_, product)| product),
            cmd.client_order_id,
            cmd.venue_order_id,
        ));

        let collection_spot_orders = Arc::clone(&spot_orders);

        let cached_submission = command.client_order_id.and_then(|id| {
            core.cache()
                .order(&id)
                .filter(|order| Some(order.instrument_id()) == command.instrument_id)
                .map(|order| order.ts_submitted())
        });

        Some(ExecutionReportTask::new(
            async move {
                let Some((instrument_id, product_type)) = instrument else {
                    anyhow::bail!("generate_order_status_report requires instrument_id: {command}");
                };

                let resolve = |order: &BybitOrder, account, instrument| {
                    collection_spot_orders.resolve(order, account, instrument)
                };

                let probe_order_ids = (product_type.is_spot()
                    && (command.client_order_id.is_some() || command.venue_order_id.is_some()))
                .then_some((command.client_order_id, command.venue_order_id));

                let mut read = http_client
                    .request_order_status_reports_scoped(
                        account_id,
                        product_type,
                        Some(instrument_id),
                        false,
                        None,
                        None,
                        None,
                        load_ids.as_deref(),
                        (None, None),
                        false,
                        Some(&resolve),
                        probe_order_ids,
                    )
                    .await?;

                let matched = read.reports.iter().position(|report| {
                    command
                        .client_order_id
                        .is_none_or(|id| report.client_order_id == Some(id))
                        && command
                            .venue_order_id
                            .is_none_or(|id| report.venue_order_id.as_str() == id.as_str())
                });

                let local_projection = matched.and_then(|index| {
                    read.spot_order_type_projections
                        .remove(&read.reports[index].report_id)
                });

                let report = if let Some(index) = matched {
                    Some(read.reports.swap_remove(index))
                } else {
                    read.into_reports()?;
                    anyhow::ensure!(
                        cached_submission.is_none_or(|submitted| submitted.is_some_and(|ts| {
                            ts > clock
                                .get_time_ns()
                                .saturating_sub(TERMINAL_ORDER_HISTORY_RETENTION)
                        })),
                        "Bybit terminal order history cannot establish absence outside its 24-hour retention"
                    );
                    None
                };

                let recovered = match &report {
                    Some(report) => {
                        collect_quote_market_executions(&http_client, &collection_state, report)
                            .await?
                    }
                    None => Vec::new(),
                };

                Ok((report, recovered, local_projection))
            },
            move |(mut report, recovered, local_projection)| {
                if let Some(report) = &mut report {
                    let classified_locally = match local_projection {
                        Some(mut projection) => spot_orders.finalize_projection(
                            &core,
                            &state,
                            report,
                            &mut projection,
                        )?,
                        None => false,
                    };

                    anyhow::ensure!(
                        dispatch_quote_market_rest_report(
                            report,
                            recovered,
                            &instruments.load(),
                            &state,
                            &emitter
                        ),
                        "waiting for authoritative quote market executions for {}",
                        report.venue_order_id,
                    );
                    cache_reconciliation_order_identity(
                        account_id,
                        Some(&core),
                        &state,
                        report,
                        classified_locally,
                        &instruments.load(),
                        &emitter,
                    )?;
                }

                Ok(report)
            },
        ))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let http_client = self.http_client.clone();
        let core = self.core.clone();
        let account_id = core.account_id;
        let state = Arc::clone(&self.dispatch_state);
        let collection_state = Arc::clone(&state);
        let instruments = Arc::clone(&self.http_client.instruments_cache);
        let emitter = self.emitter.clone();
        let product_types = cmd.instrument_id.map_or_else(
            || self.product_types(),
            |instrument_id| vec![self.get_product_type_for_instrument(instrument_id)],
        );

        let load_ids = self.config.load_ids.clone();
        let command = cmd.clone();
        let (start, end) = (cmd.start, cmd.end);

        let spot_orders = Arc::new(SpotOrderIdentities::from_cache(
            &core,
            &state,
            cmd.instrument_id,
            product_types.contains(&BybitProductType::Spot),
        ));

        let collection_spot_orders = Arc::clone(&spot_orders);

        let within_window = move |report: &OrderStatusReport| {
            start.is_none_or(|start| report.ts_last >= start)
                && end.is_none_or(|end| report.ts_last <= end)
        };

        Some(ExecutionReportTask::new(
            async move {
                let resolve = |order: &BybitOrder, account, instrument| {
                    collection_spot_orders.resolve(order, account, instrument)
                };

                let read = collect_order_status_reports(
                    &http_client,
                    account_id,
                    product_types,
                    &command,
                    load_ids.as_deref(),
                    false,
                    Some(&resolve),
                )
                .await?;
                let mut reports = read.reports;

                reports.retain(|report| !report.order_status.is_closed() || within_window(report));

                let mut collected = Vec::with_capacity(reports.len());
                for report in reports {
                    match collect_quote_market_executions(&http_client, &collection_state, &report)
                        .await
                    {
                        Ok(recovered) => collected.push((report, recovered)),
                        Err(e) => log::warn!(
                            "Deferring quote market order {}: {e:#}",
                            report.venue_order_id
                        ),
                    }
                }

                Ok((collected, read.spot_order_type_projections))
            },
            move |(mut collected, mut local_projections)| {
                let mut reports = Vec::with_capacity(collected.len());

                spot_orders.finalize_projections(
                    &core,
                    &state,
                    &mut collected,
                    |(report, _)| report,
                    &mut local_projections,
                )?;

                for (report, recovered) in collected {
                    if !within_window(&report) {
                        reports.extend(older_working_report(&core, &state, report));
                        continue;
                    }

                    if !dispatch_quote_market_rest_report(
                        &report,
                        recovered,
                        &instruments.load(),
                        &state,
                        &emitter,
                    ) {
                        continue;
                    }

                    cache_reconciliation_order_identity(
                        account_id,
                        Some(&core),
                        &state,
                        &report,
                        local_projections.contains_key(&report.report_id),
                        &instruments.load(),
                        &emitter,
                    )?;
                    reports.push(report);
                }

                Ok(reports)
            },
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let product_types = self.report_product_types(cmd.instrument_id);
        let load_ids = self.config.load_ids.clone();
        let command = cmd.clone();

        Some(ExecutionReportTask::new(
            async move {
                collect_fill_reports(
                    &http_client,
                    account_id,
                    product_types,
                    &command,
                    load_ids.as_deref(),
                    false,
                )
                .await?
                .into_reports()
            },
            Ok,
        ))
    }

    fn generate_position_status_reports_task(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let instrument_id = cmd.instrument_id;
        let product_types = self.report_product_types(instrument_id);
        let load_ids = self.config.load_ids.clone();

        Some(ExecutionReportTask::new(
            async move {
                collect_position_status_reports(
                    &http_client,
                    account_id,
                    product_types,
                    instrument_id,
                    load_ids.as_deref(),
                )
                .await
            },
            Ok,
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let task = self
            .generate_order_status_report_task(cmd)
            .expect("Bybit single-order report task");
        task.collection.await;
        (task.finish)()
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let task = self
            .generate_order_status_reports_task(cmd)
            .expect("Bybit bulk order report task");
        task.collection.await;
        (task.finish)()
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        collect_fill_reports(
            &self.http_client,
            self.core.account_id,
            self.report_product_types(cmd.instrument_id),
            &cmd,
            self.config.load_ids.as_deref(),
            false,
        )
        .await?
        .into_reports()
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        collect_position_status_reports(
            &self.http_client,
            self.core.account_id,
            self.report_product_types(cmd.instrument_id),
            cmd.instrument_id,
            self.config.load_ids.as_deref(),
        )
        .await
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        log::info!("Generating ExecutionMassStatus (lookback_mins={lookback_mins:?})");

        let ts_now = self.clock.get_time_ns();
        let start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| {
                let cutoff = ts_now.saturating_sub(lookback).as_u64();
                UnixNanos::from(cutoff / NANOSECONDS_IN_MILLISECOND * NANOSECONDS_IN_MILLISECOND)
            });

        let order_cmd = GenerateOrderStatusReportsBuilder::default()
            .ts_init(ts_now)
            .open_only(false)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let fill_cmd = GenerateFillReportsBuilder::default()
            .ts_init(ts_now)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let position_reports_fut = async {
            let product_types = self.product_types();
            let skip_spot = product_types.iter().any(|product_type| {
                !Self::provides_bulk_position_coverage_for_product_type(*product_type)
            });

            if skip_spot {
                log::info!(
                    "SPOT mass-status position coverage is unavailable because wallet balances cannot be attributed to pairs"
                );
            }

            collect_position_status_reports(
                &self.http_client,
                self.core.account_id,
                product_types,
                None,
                self.config.load_ids.as_deref(),
            )
            .await
        };

        let option_history_scoped = self
            .config
            .product_types
            .contains(&BybitProductType::Option)
            .then(|| {
                self.config
                    .load_ids
                    .as_ref()
                    .is_some_and(|ids| !ids.is_empty())
            });

        let validate_option_history = option_history_scoped == Some(true);
        let product_types = self.product_types();
        let spot_orders = SpotOrderIdentities::from_cache(
            &self.core,
            &self.dispatch_state,
            None,
            product_types.contains(&BybitProductType::Spot),
        );

        let resolve = |order: &BybitOrder, account, instrument| {
            spot_orders.resolve(order, account, instrument)
        };

        let (mut order_read, mut fill_read, position_reports) = tokio::try_join!(
            collect_order_status_reports(
                &self.http_client,
                self.core.account_id,
                product_types,
                &order_cmd,
                self.config.load_ids.as_deref(),
                validate_option_history,
                Some(&resolve),
            ),
            collect_fill_reports(
                &self.http_client,
                self.core.account_id,
                self.product_types(),
                &fill_cmd,
                self.config.load_ids.as_deref(),
                start.is_some()
            ),
            position_reports_fut,
        )?;
        let option_history_covered = option_history_scoped.unwrap_or(true);

        let orders_linked = start
            .map(|start| {
                link_bounded_fill_orders(
                    &self.core.cache(),
                    &mut order_read,
                    &mut fill_read,
                    validate_option_history,
                    start,
                )
            })
            .transpose()?
            .unwrap_or(true);

        if !option_history_covered {
            log::warn!("Bulk option fill history defaults to BTC, history is incomplete");
        }

        if !orders_linked {
            log::warn!("Reconciliation fills lack order evidence, history is incomplete");
        }

        let mut order_reports = order_read.reports;
        let mut fill_reports = fill_read.reports;
        let verified_terminal = complete_quote_market_mass_status(
            &self.http_client,
            &self.core,
            &mut order_reports,
            &mut fill_reports,
        )
        .await?;

        order_read.historical_incomplete |= spot_orders.finalize_projections(
            &self.core,
            &self.dispatch_state,
            &mut order_reports,
            |report| report,
            &mut order_read.spot_order_type_projections,
        )?;

        for report in &order_reports {
            match report.order_status {
                OrderStatus::Filled
                    if verified_terminal.contains(&report.venue_order_id)
                        && (self.dispatch_state.tracks_quote_market_order(report)
                            || restore_filled_quote_market_order(
                                &self.core,
                                &self.dispatch_state,
                                report,
                            )) =>
                {
                    // Startup reconciliation can filter fills. Leave them eligible on the live path.
                    dispatch_quote_market_rest_report(
                        report,
                        Vec::new(),
                        &self.http_client.instruments_cache.load(),
                        &self.dispatch_state,
                        &self.emitter,
                    );
                }
                OrderStatus::Filled if self.dispatch_state.tracks_quote_market_order(report) => {}
                _ => cache_reconciliation_order_identity(
                    self.core.account_id,
                    Some(&self.core),
                    &self.dispatch_state,
                    report,
                    order_read
                        .spot_order_type_projections
                        .contains_key(&report.report_id),
                    &self.http_client.instruments_cache.load(),
                    &self.emitter,
                )?,
            }
        }

        log::info!("Received {} OrderStatusReports", order_reports.len());
        log::info!("Received {} FillReports", fill_reports.len());
        log::info!("Received {} PositionReports", position_reports.len());

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *BYBIT_VENUE,
            ts_now,
            None,
        );

        // Without a lookback, bound a partial order-history read at its earliest historical
        // report so the manager applies fills without a position snapshot to order state only
        let history_start = start.or_else(|| {
            order_read.historical_incomplete.then(|| {
                order_reports
                    .iter()
                    .filter(|report| report.order_status.is_closed())
                    .map(|report| report.ts_last)
                    .chain(fill_reports.iter().map(|fill| fill.ts_event))
                    .min()
                    .unwrap_or(ts_now)
            })
        });

        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        let within_history = start.is_none_or(|start| {
            self.clock
                .get_time_ns()
                .saturating_sub(TERMINAL_ORDER_HISTORY_RETENTION)
                < start
        });

        if !within_history {
            log::warn!(
                "Reconciliation lookback reaches Bybit's 24-hour terminal-order retention, history is incomplete"
            );
        }

        let complete = within_history
            && option_history_covered
            && orders_linked
            && !order_read.historical_incomplete
            && !fill_read.historical_incomplete;

        if history_start.is_some() {
            mass_status.set_report_window(history_start, complete);
        }

        Ok(Some(mass_status))
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;
        if order.is_closed() {
            log::warn!("Cannot submit closed order {}", order.client_order_id());
            return Ok(());
        }

        let command_id = cmd.command_id;
        let instrument_id = order.instrument_id();
        let product_type = self.get_product_type_for_instrument(instrument_id);

        // Validate order params before emitting submitted event
        if let Err(denied) = validate_order(&order, product_type) {
            self.emitter
                .emit_order_denied(&order, &denied.to_string(), Some(command_id));
            return Ok(());
        }

        let tp_sl = match parse_bybit_tp_sl_params(cmd.params.as_ref()) {
            Ok(p) => p,
            Err(e) => {
                let denied = OrderDeniedReason::ValidationFailed {
                    detail: e.to_string(),
                };

                self.emitter
                    .emit_order_denied(&order, &denied.to_string(), Some(command_id));
                return Ok(());
            }
        };

        if let Err(denied) = self.validate_submit_params(&order, product_type, &tp_sl) {
            self.emitter
                .emit_order_denied(&order, &denied.to_string(), Some(command_id));
            return Ok(());
        }

        // The demo HTTP create-order entry cannot carry TP/SL trigger prices (only the mainnet
        // WS path can), so deny rather than submit an order missing the user's trigger prices.
        if self.config.environment == BybitEnvironment::Demo
            && (tp_sl.tp_trigger_price.is_some() || tp_sl.sl_trigger_price.is_some())
        {
            let denied = OrderDeniedReason::UnsupportedTpSl {
                detail: "TP/SL trigger prices are not supported in demo mode".to_string(),
            };

            self.emitter
                .emit_order_denied(&order, &denied.to_string(), Some(command_id));
            return Ok(());
        }

        if let Some((_, denied)) =
            find_reduce_only_denial(std::slice::from_ref(&order), product_type)
        {
            self.emitter
                .emit_order_denied(&order, &denied.to_string(), Some(command_id));
            return Ok(());
        }

        log::debug!("OrderSubmitted client_order_id={}", order.client_order_id());
        self.emitter.emit_order_submitted(&order, Some(command_id));

        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let bybit_side = BybitOrderSide::from(order.order_side());
        let position_idx = self.resolve_position_idx(
            instrument_id,
            bybit_side,
            order.is_reduce_only(),
            tp_sl.position_idx,
        );
        let venue_position_id =
            position_idx.and_then(|idx| make_hedge_venue_position_id(instrument_id, idx as i32));

        self.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id,
                order_side: order.order_side(),
                order_type: order.order_type(),
                venue_position_id,
            },
        );

        self.dispatch_state
            .track_quote_market_order(&order, product_type);

        // Seed for BBO reconciliation: venue may replace the submitted price
        self.dispatch_state.seed_order_snapshot(&order);

        let smp_type = self.resolve_smp_type(tp_sl.smp_type);

        if self.config.environment == BybitEnvironment::Demo {
            let http_client = self.http_client.clone();
            let account_id = self.core.account_id;
            let order_side = order.order_side();
            let order_type = order.order_type();
            let quantity = order.quantity();
            let time_in_force = order.time_in_force();
            let price = order.price();
            let trigger_price = order.trigger_price();
            let post_only = order.is_post_only();
            let reduce_only = order.is_reduce_only();
            let is_quote_quantity = order.is_quote_quantity();
            let is_leverage = tp_sl.is_leverage;
            let bbo_side_type = tp_sl.bbo_side_type;
            let bbo_level = tp_sl.bbo_level.clone();
            let native_tp_sl = tp_sl.to_native_tp_sl();
            let dispatch_state = Arc::clone(&self.dispatch_state);

            self.spawn_task("submit_order_http", async move {
                let native_tp_sl_ref = (!native_tp_sl.is_empty()).then_some(&native_tp_sl);
                let result = http_client
                    .submit_order(
                        account_id,
                        product_type,
                        instrument_id,
                        client_order_id,
                        order_side,
                        order_type,
                        quantity,
                        Some(time_in_force),
                        price,
                        trigger_price,
                        Some(post_only),
                        reduce_only,
                        is_quote_quantity,
                        is_leverage,
                        position_idx,
                        bbo_side_type,
                        bbo_level,
                        smp_type,
                        native_tp_sl_ref,
                    )
                    .await;

                if let Err(e) = result {
                    if let Some(reason) = submit_rejection_reason(&e) {
                        emit_submit_rejection(
                            &dispatch_state,
                            &emitter,
                            account_id,
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            clock.get_time_ns(),
                            &e,
                            reason,
                            command_id,
                        );
                        anyhow::bail!("submit order rejected: {reason}");
                    }

                    log::warn!(
                        "Submit failure without confirmed venue rejection for {client_order_id}: \
                         {e}; awaiting reconciliation",
                    );
                    return Ok(());
                }

                Ok(())
            });

            return Ok(());
        }

        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
        let params = Self::build_ws_place_params(
            &order,
            product_type,
            raw_symbol,
            &tp_sl,
            position_idx,
            smp_type,
        )?;

        let ws_trade = self.ws_trade.clone();
        let dispatch_state = Arc::clone(&self.dispatch_state);

        self.spawn_task("submit_order", async move {
            let req_id = UUID4::new().to_string();
            dispatch_state.pending_requests.insert(
                req_id.clone(),
                (
                    vec![client_order_id],
                    vec![None],
                    PendingOperation::Place,
                    vec![Some(command_id)],
                    None,
                ),
            );

            let option_price_instrument =
                (product_type == BybitProductType::Option).then_some(instrument_id);

            if let Err(e) = ws_trade
                .place_order_with_id(params, req_id.clone(), option_price_instrument)
                .await
            {
                dispatch_state.pending_requests.remove(&req_id);
                dispatch_state.cleanup_rejected_order(client_order_id);
                let reason = e.to_string();
                emitter.emit_order_rejected_event(
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    &reason,
                    clock.get_time_ns(),
                    false,
                    Some(command_id),
                );
            }

            Ok(())
        });

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        if cmd.order_list.client_order_ids.is_empty() {
            return Ok(());
        }

        let command_id = cmd.command_id;

        let tp_sl = match parse_bybit_tp_sl_params(cmd.params.as_ref()) {
            Ok(p) => p,
            Err(e) => {
                let cache = self.core.cache();
                let denied = OrderDeniedReason::ValidationFailed {
                    detail: e.to_string(),
                }
                .to_string();

                for cid in &cmd.order_list.client_order_ids {
                    if let Some(order) = cache.order(cid) {
                        self.emitter
                            .emit_order_denied(&order, &denied, Some(command_id));
                    }
                }
                return Ok(());
            }
        };

        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);

        // The demo HTTP create-order entry cannot carry TP/SL trigger prices (only the mainnet
        // WS path can), so deny rather than submit orders missing the user's trigger prices.
        if self.config.environment == BybitEnvironment::Demo
            && (tp_sl.tp_trigger_price.is_some() || tp_sl.sl_trigger_price.is_some())
        {
            let cache = self.core.cache();
            let denied = OrderDeniedReason::UnsupportedTpSl {
                detail: "TP/SL trigger prices are not supported in demo mode".to_string(),
            }
            .to_string();

            for cid in &cmd.order_list.client_order_ids {
                if let Some(order) = cache.order(cid) {
                    self.emitter
                        .emit_order_denied(&order, &denied, Some(command_id));
                }
            }
            return Ok(());
        }

        let strategy_id = cmd.strategy_id;

        let mut valid_orders = Vec::with_capacity(cmd.order_list.client_order_ids.len());
        {
            let cache = self.core.cache();
            let order_list_id = cmd.order_list.id;
            let list_denied = || OrderDeniedReason::OrderListDenied { order_list_id };
            // (offending leg, reason for the offending leg, reason for the remaining legs). A
            // single offending leg carries its specific reason and the rest render
            // `ORDER_LIST_DENIED`; a list-level failure renders the same reason for every leg.
            let mut denial: Option<(ClientOrderId, OrderDeniedReason, OrderDeniedReason)> = None;

            for cid in &cmd.order_list.client_order_ids {
                let Some(order) = cache.order(cid) else {
                    let reason = OrderDeniedReason::OrderListIncomplete { order_list_id };
                    denial = Some((*cid, reason.clone(), reason));
                    break;
                };

                if order.is_closed() {
                    denial = Some((
                        *cid,
                        OrderDeniedReason::ValidationFailed {
                            detail: format!("cannot submit closed order {cid}"),
                        },
                        list_denied(),
                    ));
                    break;
                }

                if let Err(reason) = validate_order(&order, product_type) {
                    denial = Some((*cid, reason, list_denied()));
                    break;
                }

                let validation =
                    validate_option_batch_instrument(instrument_id, order.instrument_id())
                        .and_then(|()| self.validate_submit_params(&order, product_type, &tp_sl));

                if let Err(reason) = validation {
                    denial = Some((*cid, reason, list_denied()));
                    break;
                }

                valid_orders.push(order.clone());
            }

            // Deny the entire list if any leg fails validation
            let denial = denial.or_else(|| {
                find_reduce_only_denial(&valid_orders, product_type)
                    .map(|(offender, reason)| (offender, reason, list_denied()))
            });

            if let Some((offender, offender_reason, rest_reason)) = denial {
                let offender_reason = offender_reason.to_string();
                let rest_reason = rest_reason.to_string();

                for cid in &cmd.order_list.client_order_ids {
                    if let Some(order) = cache.order(cid) {
                        let reason = if *cid == offender {
                            offender_reason.as_str()
                        } else {
                            rest_reason.as_str()
                        };

                        self.emitter
                            .emit_order_denied(&order, reason, Some(command_id));
                    }
                }
                return Ok(());
            }
        }

        if valid_orders.is_empty() {
            return Ok(());
        }

        for order in &valid_orders {
            self.emitter.emit_order_submitted(order, Some(command_id));
            let bybit_side = BybitOrderSide::from(order.order_side());
            let position_idx = self.resolve_position_idx(
                instrument_id,
                bybit_side,
                order.is_reduce_only(),
                tp_sl.position_idx,
            );
            let venue_position_id = position_idx
                .and_then(|idx| make_hedge_venue_position_id(instrument_id, idx as i32));
            self.dispatch_state.order_identities.insert(
                order.client_order_id(),
                OrderIdentity {
                    instrument_id,
                    strategy_id,
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    venue_position_id,
                },
            );

            self.dispatch_state
                .track_quote_market_order(order, product_type);
            self.dispatch_state.seed_order_snapshot(order);
        }

        let emitter = self.emitter.clone();
        let clock = self.clock;

        let smp_type = self.resolve_smp_type(tp_sl.smp_type);

        // Demo mode: submit individually via HTTP
        if self.config.environment == BybitEnvironment::Demo {
            let http_client = self.http_client.clone();
            let account_id = self.core.account_id;
            let is_leverage = tp_sl.is_leverage;
            let bbo_side_type = tp_sl.bbo_side_type;
            let bbo_level = tp_sl.bbo_level.clone();
            let native_tp_sl = tp_sl.to_native_tp_sl();
            let dispatch_state = Arc::clone(&self.dispatch_state);

            let order_data: Vec<_> = valid_orders
                .iter()
                .map(|o| {
                    let bybit_side = BybitOrderSide::from(o.order_side());
                    let position_idx = self.resolve_position_idx(
                        instrument_id,
                        bybit_side,
                        o.is_reduce_only(),
                        tp_sl.position_idx,
                    );
                    (
                        o.client_order_id(),
                        o.order_side(),
                        o.order_type(),
                        o.quantity(),
                        o.time_in_force(),
                        o.price(),
                        o.trigger_price(),
                        o.is_post_only(),
                        o.is_reduce_only(),
                        o.is_quote_quantity(),
                        position_idx,
                    )
                })
                .collect();

            self.spawn_task("submit_order_list_http", async move {
                let native_tp_sl_ref = (!native_tp_sl.is_empty()).then_some(&native_tp_sl);

                for (
                    cid,
                    side,
                    otype,
                    qty,
                    tif,
                    price,
                    trigger,
                    post_only,
                    reduce,
                    quote_qty,
                    position_idx,
                ) in order_data
                {
                    if let Err(e) = http_client
                        .submit_order(
                            account_id,
                            product_type,
                            instrument_id,
                            cid,
                            side,
                            otype,
                            qty,
                            Some(tif),
                            price,
                            trigger,
                            Some(post_only),
                            reduce,
                            quote_qty,
                            is_leverage,
                            position_idx,
                            bbo_side_type,
                            bbo_level.clone(),
                            smp_type,
                            native_tp_sl_ref,
                        )
                        .await
                    {
                        if let Some(reason) = submit_rejection_reason(&e) {
                            emit_submit_rejection(
                                &dispatch_state,
                                &emitter,
                                account_id,
                                strategy_id,
                                instrument_id,
                                cid,
                                clock.get_time_ns(),
                                &e,
                                reason,
                                command_id,
                            );
                            continue;
                        }

                        log::warn!(
                            "Submit failure without confirmed venue rejection for {cid}: {e}; \
                             awaiting reconciliation",
                        );
                    }
                }
                Ok(())
            });

            return Ok(());
        }

        // Live mode: batch submit via WebSocket
        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());

        let mut order_params = Vec::with_capacity(valid_orders.len());
        let mut client_order_ids = Vec::with_capacity(valid_orders.len());

        for order in &valid_orders {
            let bybit_side = BybitOrderSide::from(order.order_side());
            let position_idx = self.resolve_position_idx(
                instrument_id,
                bybit_side,
                order.is_reduce_only(),
                tp_sl.position_idx,
            );
            let params = Self::build_ws_place_params(
                order,
                product_type,
                raw_symbol,
                &tp_sl,
                position_idx,
                smp_type,
            )
            .expect("validated above");
            order_params.push(params);
            client_order_ids.push(order.client_order_id());
        }

        let ws_trade = self.ws_trade.clone();
        let dispatch_state = Arc::clone(&self.dispatch_state);

        self.spawn_task("submit_order_list", async move {
            let mut req_ids = Vec::new();
            let option_price_instrument =
                (product_type == BybitProductType::Option).then_some(instrument_id);

            if let Err(e) = ws_trade
                .batch_place_orders_tracked(
                    order_params,
                    option_price_instrument,
                    |req_id, range| {
                        let ids = client_order_ids[range].to_vec();
                        let venue_ids = vec![None; ids.len()];
                        let command_ids = vec![Some(command_id); ids.len()];
                        req_ids.push(req_id.to_owned());
                        dispatch_state.pending_requests.insert(
                            req_id.to_owned(),
                            (ids, venue_ids, PendingOperation::Place, command_ids, None),
                        );
                    },
                )
                .await
            {
                for req_id in req_ids {
                    dispatch_state.pending_requests.remove(&req_id);
                }
                let reason = e.to_string();
                let ts_event = clock.get_time_ns();

                for client_order_id in client_order_ids {
                    dispatch_state.cleanup_rejected_order(client_order_id);
                    emitter.emit_order_rejected_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        &reason,
                        ts_event,
                        false,
                        Some(command_id),
                    );
                }
            }
            Ok(())
        });

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);
        let client_order_id = cmd.client_order_id;
        let strategy_id = cmd.strategy_id;
        let venue_order_id = cmd.venue_order_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let has_order_iv = cmd
            .params
            .as_ref()
            .and_then(|p| p.get("order_iv"))
            .is_some();

        let validation = if self.config.environment == BybitEnvironment::Demo && has_order_iv {
            Err("Option params (order_iv) are not supported in demo mode".to_string())
        } else {
            self.http_client
                .validate_order_price(product_type, instrument_id, cmd.price)
                .map_err(|e| format!("{e:#}"))
        };

        if let Err(reason) = validation {
            log::warn!("Modify command failed local validation for {client_order_id}: {reason}");
            emitter.emit_order_modify_denied_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                &reason,
                clock.get_time_ns(),
                Some(cmd.command_id),
            );
            return Ok(());
        }

        if self.config.environment == BybitEnvironment::Demo {
            let http_client = self.http_client.clone();
            let account_id = self.core.account_id;
            let quantity = cmd.quantity;
            let price = cmd.price;
            let trigger_price = cmd.trigger_price;

            self.spawn_task("modify_order_http", async move {
                let result = http_client
                    .modify_order(
                        account_id,
                        product_type,
                        instrument_id,
                        Some(client_order_id),
                        venue_order_id,
                        quantity,
                        price,
                        trigger_price,
                    )
                    .await;

                if let Err(e) = result {
                    match classify_modify_http_failure(&e) {
                        CommandFailure::VenueRejected(reason) => {
                            let ts_event = clock.get_time_ns();
                            emitter.emit_order_modify_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                venue_order_id,
                                &format!("modify-order-error: {reason}"),
                                ts_event,
                                Some(cmd.command_id),
                            );
                            anyhow::bail!("modify order rejected: {reason}");
                        }
                        CommandFailure::NotSent(reason) => {
                            emitter.emit_order_modify_denied_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                venue_order_id,
                                &reason,
                                clock.get_time_ns(),
                                Some(cmd.command_id),
                            );
                        }
                        CommandFailure::Ambiguous(reason) => {
                            log::warn!(
                                "Ambiguous HTTP modify failure for {client_order_id}, awaiting reconciliation: {reason}"
                            );
                        }
                    }
                }

                Ok(())
            });

            return Ok(());
        }

        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());

        let params = match Self::build_ws_amend_params(&cmd, product_type, raw_symbol) {
            Ok(params) => params,
            Err(reason) => {
                log::warn!(
                    "Modify command failed local validation for {client_order_id}: {reason}",
                );
                emitter.emit_order_modify_denied_event(
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    venue_order_id,
                    &reason,
                    clock.get_time_ns(),
                    Some(cmd.command_id),
                );
                return Ok(());
            }
        };

        let ws_trade = self.ws_trade.clone();
        let dispatch_state = Arc::clone(&self.dispatch_state);
        let req_id = UUID4::new().to_string();
        let option_price_instrument = (product_type == BybitProductType::Option
            && cmd.price.is_some())
        .then_some(instrument_id);

        {
            let _guard = dispatch_state.lock_order_lifecycle();
            let order = self.pending_amend_order(&cmd);
            dispatch_state.pending_amend_requests.lock().insert(
                &req_id,
                PendingAmendRequest {
                    orders: vec![order],
                    batch: false,
                    option_price_claimed: option_price_instrument.is_some(),
                },
            );
        }

        let task_req_id = req_id.clone();

        let spawned = self.spawn_task("modify_order", async move {
            if let Err(e) = ws_trade
                .amend_order_with_id(params, task_req_id.clone(), option_price_instrument)
                .await
            {
                dispatch_state
                    .pending_amend_requests
                    .lock()
                    .remove(&task_req_id);
                emitter.emit_order_modify_denied_event(
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    venue_order_id,
                    &e.to_string(),
                    clock.get_time_ns(),
                    Some(cmd.command_id),
                );
            }

            Ok(())
        });

        if !spawned {
            self.dispatch_state
                .pending_amend_requests
                .lock()
                .remove(&req_id);
        }

        Ok(())
    }

    fn batch_modify_orders(&self, cmd: BatchModifyOrders) -> anyhow::Result<()> {
        if cmd.modifies.is_empty() {
            return Ok(());
        }

        if self.config.environment == BybitEnvironment::Demo {
            for modify in cmd.modifies {
                self.modify_order(modify)?;
            }

            return Ok(());
        }

        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);
        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let mut amend_params = Vec::with_capacity(cmd.modifies.len());
        let mut modifies = Vec::with_capacity(cmd.modifies.len());

        for modify in cmd.modifies {
            let params = validate_option_batch_instrument(instrument_id, modify.instrument_id)
                .map_err(|e| e.to_string())
                .and_then(|()| {
                    self.http_client
                        .validate_order_price(product_type, instrument_id, modify.price)
                        .map_err(|e| format!("{e:#}"))
                })
                .and_then(|()| Self::build_ws_amend_params(&modify, product_type, raw_symbol));

            match params {
                Ok(params) => {
                    amend_params.push(params);
                    modifies.push(modify);
                }
                Err(reason) => {
                    log::warn!(
                        "Modify command failed local validation for {}: {reason}",
                        modify.client_order_id,
                    );
                    emitter.emit_order_modify_denied_event(
                        modify.strategy_id,
                        modify.instrument_id,
                        modify.client_order_id,
                        modify.venue_order_id,
                        &reason,
                        clock.get_time_ns(),
                        Some(modify.command_id),
                    );
                }
            }
        }

        if amend_params.is_empty() {
            return Ok(());
        }

        let ws_trade = self.ws_trade.clone();
        let dispatch_state = Arc::clone(&self.dispatch_state);

        let req_ids = BybitWebSocketClient::batch_request_ids(product_type, amend_params.len());
        let chunk_limit = batch_send_limit(product_type);
        let option_price_instrument =
            (product_type == BybitProductType::Option).then_some(instrument_id);

        let orders = self.register_batch_amend_requests(
            &modifies,
            &amend_params,
            &req_ids,
            chunk_limit,
            option_price_instrument,
        );

        let task_req_ids = req_ids.clone();

        let spawned = self.spawn_task("batch_modify_orders", async move {
            if let Err(e) = ws_trade
                .batch_amend_orders_with_ids(
                    amend_params,
                    task_req_ids.clone(),
                    option_price_instrument,
                )
                .await
            {
                dispatch_state
                    .pending_amend_requests
                    .lock()
                    .remove_batch(&task_req_ids);

                let reason = e.to_string();
                let ts_event = clock.get_time_ns();

                for order in orders {
                    emitter.emit_order_modify_denied_event(
                        order.strategy_id,
                        instrument_id,
                        order.client_order_id,
                        order.venue_order_id,
                        &reason,
                        ts_event,
                        Some(order.command_id),
                    );
                }
            }

            Ok(())
        });

        if !spawned {
            self.dispatch_state
                .pending_amend_requests
                .lock()
                .remove_batch(&req_ids);
        }

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);
        let client_order_id = cmd.client_order_id;
        let strategy_id = cmd.strategy_id;
        let venue_order_id = cmd.venue_order_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        if self.config.environment == BybitEnvironment::Demo {
            let http_client = self.http_client.clone();
            let account_id = self.core.account_id;

            let dispatch_state = Arc::clone(&self.dispatch_state);
            let spot_orders = SpotOrderIdentities::for_order(
                &self.core,
                &dispatch_state,
                Some(product_type),
                Some(client_order_id),
                venue_order_id,
            );
            self.spawn_task("cancel_order_http", async move {
                let resolve = |order: &BybitOrder, account, instrument| {
                    spot_orders.resolve_tracked(&dispatch_state, order, account, instrument)
                };

                let result = http_client
                    .cancel_order_with_status(
                        account_id,
                        product_type,
                        instrument_id,
                        Some(client_order_id),
                        venue_order_id,
                        Some(&resolve),
                    )
                    .await;

                if let Ok((ref report, status, classified_locally)) = result
                    && (!product_type.is_spot() || cancel_report_matches(report, client_order_id, venue_order_id))
                {
                    emit_cancel_confirmation(&http_client, &dispatch_state, &emitter, strategy_id, client_order_id, report, status, classified_locally);
                }

                if let Err(e) = result {
                    match classify_cancel_http_failure(&e) {
                        CommandFailure::VenueRejected(reason) => {
                            let ts_event = clock.get_time_ns();
                            emitter.emit_order_cancel_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                venue_order_id,
                                &format!("cancel-order-error: {reason}"),
                                ts_event,
                                Some(cmd.command_id),
                            );
                            anyhow::bail!("cancel order rejected: {reason}");
                        }
                        CommandFailure::NotSent(reason) => {
                            emitter.emit_order_cancel_denied_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                venue_order_id,
                                &reason,
                                clock.get_time_ns(),
                                Some(cmd.command_id),
                            );
                        }
                        CommandFailure::Ambiguous(reason) => {
                            log::warn!(
                                "Ambiguous HTTP cancel failure for {client_order_id}, awaiting reconciliation: {reason}"
                            );
                        }
                    }
                }

                Ok(())
            });

            return Ok(());
        }

        let raw_symbol = extract_raw_symbol(instrument_id.symbol.as_str());

        let params = BybitWsCancelOrderParams {
            category: product_type,
            symbol: Ustr::from(raw_symbol),
            order_id: cmd.venue_order_id.map(|v| v.to_string()),
            order_link_id: Some(cmd.client_order_id.to_string()),
        };

        let ws_trade = self.ws_trade.clone();
        let dispatch_state = Arc::clone(&self.dispatch_state);

        self.spawn_task("cancel_order", async move {
            let req_id = UUID4::new().to_string();
            dispatch_state.pending_requests.insert(
                req_id.clone(),
                (
                    vec![client_order_id],
                    vec![venue_order_id],
                    PendingOperation::Cancel,
                    vec![Some(cmd.command_id)],
                    None,
                ),
            );

            if let Err(e) = ws_trade.cancel_order_with_id(params, req_id.clone()).await {
                dispatch_state.pending_requests.remove(&req_id);
                emitter.emit_order_cancel_denied_event(
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    venue_order_id,
                    &e.to_string(),
                    clock.get_time_ns(),
                    Some(cmd.command_id),
                );
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        if cmd.order_side.is_some() {
            let cancel_all_id = cmd.causation_id.unwrap_or(cmd.command_id);

            // Bybit cancel-all has no side parameter, so select matching open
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
                        command_id: cancel_all_id,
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
                command_id: cancel_all_id,
                ts_init: cmd.ts_init,
                params: cmd.params,
                correlation_id: cmd.correlation_id,
                causation_id: cmd.causation_id,
            });
        }

        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);
        let account_id = self.core.account_id;
        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();

        let mut orders: Vec<_> = self
            .core
            .cache()
            .orders_open(None, Some(&instrument_id), None, Some(&account_id), None)
            .into_iter()
            .map(|order| {
                (
                    order.client_order_id(),
                    order.venue_order_id(),
                    order.strategy_id(),
                )
            })
            .collect();

        let timeout = Duration::from_secs(self.config.http_timeout_secs);
        let interval = Duration::from_millis(self.config.retry_delay_initial_ms.max(1));

        let dispatch_state = Arc::clone(&self.dispatch_state);
        self.spawn_task("cancel_all_orders", async move {
            let deadline = tokio::time::Instant::now()
                .checked_add(timeout)
                .context("Bybit cancel-all deadline exceeds the clock range")?;
            let token = http_client.cancellation_token();

            let confirmation = async {
                let result = http_client
                    .cancel_all_orders_with_history(
                        account_id,
                        product_type,
                        instrument_id,
                        deadline,
                        |report, status| {
                            if report.order_status.is_closed()
                                && let Some(index) = orders.iter().position(
                                    |(client_order_id, venue_order_id, _)| {
                                        cancel_report_matches(
                                            report,
                                            *client_order_id,
                                            *venue_order_id,
                                        )
                                    },
                                )
                            {
                                let (client_order_id, _, strategy_id) = orders.swap_remove(index);
                                emit_cancel_confirmation(
                                    &http_client,
                                    &dispatch_state,
                                    &emitter,
                                    strategy_id,
                                    client_order_id,
                                    report,
                                    status,
                                    false,
                                );
                            }
                        },
                    )
                    .await
                    .map(|_| ())
                    .with_context(|| format!("failed to cancel Bybit orders for {instrument_id}"));

                if !product_type.is_spot() && result.is_err() {
                    return result;
                }

                while !orders.is_empty() && (!product_type.is_spot() || !token.is_cancelled()) {
                    confirm_cancel_all_orders(
                        &http_client,
                        account_id,
                        product_type,
                        instrument_id,
                        &mut orders,
                        &dispatch_state,
                        &emitter,
                    )
                    .await;

                    if !orders.is_empty() {
                        tokio::time::sleep(interval).await;
                    }
                }

                result
            };

            tokio::time::timeout_at(deadline, confirmation)
                .await
                .context("timed out confirming Bybit cancel-all orders")?
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        if cmd.cancels.is_empty() {
            return Ok(());
        }

        if self.config.environment == BybitEnvironment::Demo {
            for cancel in cmd.cancels {
                self.cancel_order(cancel)?;
            }

            return Ok(());
        }

        let instrument_id = cmd.instrument_id;
        let product_type = self.get_product_type_for_instrument(instrument_id);
        let emitter = self.emitter.clone();
        let clock = self.clock;

        let raw_symbol = Ustr::from(extract_raw_symbol(instrument_id.symbol.as_str()));

        let mut cancel_params = Vec::with_capacity(cmd.cancels.len());
        let strategy_ids: Vec<_> = cmd.cancels.iter().map(|c| c.strategy_id).collect();
        let client_order_ids: Vec<_> = cmd.cancels.iter().map(|c| c.client_order_id).collect();
        let command_ids: Vec<_> = cmd.cancels.iter().map(|c| c.command_id).collect();
        let venue_order_ids: Vec<_> = cmd.cancels.iter().map(|c| c.venue_order_id).collect();

        for cancel in &cmd.cancels {
            cancel_params.push(BybitWsCancelOrderParams {
                category: product_type,
                symbol: raw_symbol,
                order_id: cancel.venue_order_id.map(|v| v.to_string()),
                order_link_id: Some(cancel.client_order_id.to_string()),
            });
        }

        let ws_trade = self.ws_trade.clone();
        let dispatch_state = Arc::clone(&self.dispatch_state);

        self.spawn_task("batch_cancel_orders", async move {
            let req_ids =
                BybitWebSocketClient::batch_request_ids(product_type, cancel_params.len());
            let chunk_limit = batch_send_limit(product_type);

            for (req_id, ((chunk_cids, chunk_voids), chunk_commands)) in req_ids.iter().zip(
                client_order_ids
                    .chunks(chunk_limit)
                    .map(|chunk| chunk.to_vec())
                    .zip(
                        venue_order_ids
                            .chunks(chunk_limit)
                            .map(|chunk| chunk.to_vec()),
                    )
                    .zip(command_ids.chunks(chunk_limit)),
            ) {
                dispatch_state.pending_requests.insert(
                    req_id.clone(),
                    (
                        chunk_cids,
                        chunk_voids,
                        PendingOperation::Cancel,
                        chunk_commands.iter().copied().map(Some).collect(),
                        None,
                    ),
                );
            }

            if let Err(e) = ws_trade
                .batch_cancel_orders_with_ids(cancel_params, req_ids.clone())
                .await
            {
                for req_id in req_ids {
                    dispatch_state.pending_requests.remove(&req_id);
                }
                let reason = e.to_string();
                let ts_event = clock.get_time_ns();

                for (((strategy_id, client_order_id), venue_order_id), command_id) in strategy_ids
                    .into_iter()
                    .zip(client_order_ids)
                    .zip(venue_order_ids)
                    .zip(command_ids)
                {
                    emitter.emit_order_cancel_denied_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        venue_order_id,
                        &reason,
                        ts_event,
                        Some(command_id),
                    );
                }
            }
            Ok(())
        });

        Ok(())
    }
}

fn validate_order(
    order: &OrderAny,
    product_type: BybitProductType,
) -> Result<(), OrderDeniedReason> {
    let order_type = order.order_type();
    let (bybit_order_type, is_conditional) = map_order_type(order_type)
        .map_err(|_| OrderDeniedReason::UnsupportedOrderType { order_type })?;

    map_time_in_force(
        bybit_order_type,
        Some(order.time_in_force()),
        Some(order.is_post_only()),
    )
    .map_err(OrderDeniedReason::UnsupportedTimeInForce)?;

    if product_type == BybitProductType::Option && is_conditional {
        return Err(OrderDeniedReason::UnsupportedOrderType {
            order_type: order.order_type(),
        });
    }

    Ok(())
}

fn find_reduce_only_denial(
    orders: &[OrderAny],
    product_type: BybitProductType,
) -> Option<(ClientOrderId, OrderDeniedReason)> {
    if !product_type.is_spot() {
        return None;
    }

    let offender = orders.iter().find(|order| order.is_reduce_only())?;
    Some((
        offender.client_order_id(),
        OrderDeniedReason::UnsupportedReduceOnly,
    ))
}

fn validate_option_batch_instrument(
    instrument_id: InstrumentId,
    leg_instrument_id: InstrumentId,
) -> Result<(), OrderDeniedReason> {
    if instrument_id != leg_instrument_id
        && [instrument_id, leg_instrument_id].into_iter().any(|id| {
            BybitProductType::from_suffix(id.symbol.as_str()) == Some(BybitProductType::Option)
        })
    {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: format!(
                "Bybit option batch instrument {leg_instrument_id} must match {instrument_id}"
            ),
        });
    }

    Ok(())
}

async fn confirm_cancel_all_orders(
    http_client: &BybitHttpClient,
    account_id: AccountId,
    product_type: BybitProductType,
    instrument_id: InstrumentId,
    orders: &mut Vec<(ClientOrderId, Option<VenueOrderId>, StrategyId)>,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    for index in (0..orders.len()).rev() {
        let (client_order_id, venue_order_id, strategy_id) = orders[index];

        match http_client
            .query_order_with_status(
                account_id,
                product_type,
                instrument_id,
                Some(client_order_id),
                venue_order_id,
                None,
                None,
            )
            .await
        {
            Ok(Some((report, status, _)))
                if report.order_status.is_closed()
                    && (!product_type.is_spot()
                        || cancel_report_matches(&report, client_order_id, venue_order_id)) =>
            {
                orders.swap_remove(index);
                emit_cancel_confirmation(
                    http_client,
                    state,
                    emitter,
                    strategy_id,
                    client_order_id,
                    &report,
                    status,
                    false,
                );
            }
            Err(e) if !is_pending_cancel_confirmation(&e, product_type.is_spot()) => {
                orders.swap_remove(index);
                log::warn!("Failed to confirm Bybit cancel-all for {client_order_id}: {e:#}");
            }
            _ => {}
        }
    }
}

fn cancel_report_matches(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
) -> bool {
    venue_order_id.map_or(report.client_order_id == Some(client_order_id), |id| {
        id == report.venue_order_id
    })
}

#[expect(clippy::too_many_arguments)]
fn emit_cancel_confirmation(
    http_client: &BybitHttpClient,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    strategy_id: StrategyId,
    client_order_id: ClientOrderId,
    report: &OrderStatusReport,
    status: BybitOrderStatus,
    classified_locally: bool,
) {
    // Status reports can infer fills before the execution stream delivers them
    if report.order_status != OrderStatus::Canceled {
        return;
    }

    let spot_cancel = (report.order_type == OrderType::Limit
        || STOP_ORDER_TYPES.contains(&report.order_type))
        && BybitProductType::from_suffix(report.instrument_id.symbol.as_str())
            == Some(BybitProductType::Spot);
    let _guard = spot_cancel.then(|| state.lock_order_lifecycle());

    if spot_cancel {
        if classified_locally && let Err(e) = state.validate_report_binding(report) {
            log::warn!("Deferring cancellation confirmation for {client_order_id}: {e}");
            return;
        }

        if has_terminal_confirmation(state, client_order_id) {
            return;
        }

        if spot_cancel_after_trigger(status, report.filled_qty)
            && let Some(identity) = state.order_identities.get(&client_order_id)
        {
            ensure_order_events(
                client_order_id,
                report.account_id,
                report.venue_order_id,
                &identity,
                true,
                report.ts_last,
                state,
                emitter,
            );
        }

        if state.fast_execution
            && has_pending_fast_execution(report.venue_order_id, state)
            && let Some(instrument) = http_client
                .instruments_cache
                .load()
                .get(&report.instrument_id.symbol.inner())
        {
            drain_pending_fast_executions(
                report.venue_order_id,
                instrument,
                report.account_id,
                report.ts_init,
                state,
                emitter,
            );
        }

        cleanup_terminal_when_ready(client_order_id, report.filled_qty, state);
    }

    state.retire_amend_refusals(client_order_id);

    let canceled = OrderCanceled::new(
        emitter.trader_id(),
        strategy_id,
        report.instrument_id,
        client_order_id,
        UUID4::new(),
        report.ts_last,
        report.ts_init,
        false,
        Some(report.venue_order_id),
        Some(report.account_id),
        None,
        None,
    );
    emitter.send_order_event(OrderEventAny::Canceled(canceled));
}

fn classify_cancel_http_failure(error: &anyhow::Error) -> CommandFailure {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<BybitCancelOrderError>().is_some())
    {
        return CommandFailure::ambiguous(error.to_string());
    }

    classify_http_failure(error)
}

fn classify_modify_http_failure(error: &anyhow::Error) -> CommandFailure {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<BybitModifyOrderError>().is_some())
    {
        return CommandFailure::ambiguous(error.to_string());
    }

    classify_http_failure(error)
}

fn http_order_error_is_ambiguous(code: i32) -> bool {
    is_bybit_ambiguous_order_error_code(i64::from(code))
}

fn classify_http_failure(error: &anyhow::Error) -> CommandFailure {
    let reason = error.to_string();

    for cause in error.chain() {
        let Some(http_error) = cause.downcast_ref::<BybitHttpError>() else {
            continue;
        };

        return match http_error {
            BybitHttpError::BybitError { error_code, .. }
                if http_order_error_is_ambiguous(*error_code) =>
            {
                CommandFailure::Ambiguous(reason)
            }
            BybitHttpError::BybitError { .. } => CommandFailure::VenueRejected(reason),
            BybitHttpError::MissingCredentials
            | BybitHttpError::ValidationError(_)
            | BybitHttpError::BuildError(_) => CommandFailure::NotSent(reason),
            BybitHttpError::JsonError(_)
            | BybitHttpError::Canceled(_)
            | BybitHttpError::NetworkError(_)
            | BybitHttpError::UnexpectedStatus { .. } => CommandFailure::Ambiguous(reason),
        };
    }

    CommandFailure::NotSent(reason)
}

fn link_bounded_fill_orders(
    cache: &Cache,
    orders: &mut ReportRead<OrderStatusReport>,
    fills: &mut ReportRead<FillReport>,
    validate_option_history: bool,
    start: UnixNanos,
) -> anyhow::Result<bool> {
    let mut option_history_complete = true;
    if validate_option_history {
        option_history_complete = reconcile_option_order_groups(cache, orders, fills)?;
        deduplicate_option_fills(&mut fills.reports)?;
        option_history_complete &=
            new_option_filled_quantities_covered(cache, &orders.reports, &fills.reports, start);
    }

    let order_ids: AHashSet<_> = orders
        .reports
        .iter()
        .map(|report| report.venue_order_id)
        .collect();
    Ok(option_history_complete
        && fills.reports.iter().all(|fill| {
            order_ids.contains(&fill.venue_order_id)
                || fill
                    .client_order_id
                    .is_some_and(|id| cache.order_exists(&id))
                || cache
                    .client_order_id(&fill.venue_order_id)
                    .is_some_and(|id| cache.order_exists(id))
        }))
}

fn reconcile_option_order_groups(
    cache: &Cache,
    orders: &mut ReportRead<OrderStatusReport>,
    fills: &mut ReportRead<FillReport>,
) -> anyhow::Result<bool> {
    let (identities, conflicts) = option_order_groups(cache, orders, fills);
    if let Some(report) = orders.reports.iter().find(|report| {
        conflicts.contains(&report.venue_order_id) && !report.order_status.is_closed()
    }) {
        anyhow::bail!(
            "Conflicting identity for working Bybit option order {}",
            report.venue_order_id
        );
    }

    if !conflicts.is_empty() {
        log::warn!(
            "Withholding {} Bybit option order group(s) with conflicting identity",
            conflicts.len()
        );
        orders
            .reports
            .retain(|report| !conflicts.contains(&report.venue_order_id));
        fills
            .reports
            .retain(|fill| !conflicts.contains(&fill.venue_order_id));
    }

    for order in &mut orders.reports {
        if let Some(identity) = identities.get(&order.venue_order_id) {
            order.client_order_id = identity.client_order_id;
            order.order_side = identity.side;
        }
    }

    for fill in &mut fills.reports {
        if let Some(identity) = identities.get(&fill.venue_order_id) {
            fill.client_order_id = identity.client_order_id;
        }
    }

    Ok(conflicts.is_empty())
}

fn deduplicate_option_fills(fills: &mut Vec<FillReport>) -> anyhow::Result<()> {
    let mut indices = AHashMap::<_, usize>::new();
    let mut unique: Vec<FillReport> = Vec::with_capacity(fills.len());
    for mut fill in std::mem::take(fills) {
        if BybitProductType::from_suffix(fill.instrument_id.symbol.as_str())
            == Some(BybitProductType::Option)
        {
            let key = (fill.instrument_id, fill.trade_id);
            if let Some(index) = indices.get(&key) {
                let first = &unique[*index];
                fill.report_id = first.report_id;
                anyhow::ensure!(
                    &fill == first,
                    "Conflicting option execution {} for {}",
                    fill.trade_id,
                    fill.instrument_id
                );
                continue;
            }

            indices.insert(key, unique.len());
        }

        unique.push(fill);
    }

    *fills = unique;
    Ok(())
}

fn new_option_filled_quantities_covered(
    cache: &Cache,
    orders: &[OrderStatusReport],
    fills: &[FillReport],
    start: UnixNanos,
) -> bool {
    let mut fills_by_order = AHashMap::<_, Vec<_>>::new();
    for fill in fills {
        fills_by_order
            .entry(fill.venue_order_id)
            .or_default()
            .push(fill);
    }

    orders.iter().all(|order| {
        if order.ts_accepted < start
            || order.filled_qty.is_zero()
            || BybitProductType::from_suffix(order.instrument_id.symbol.as_str())
                != Some(BybitProductType::Option)
        {
            return true;
        }

        let cached_order = order
            .client_order_id
            .or_else(|| cache.client_order_id(&order.venue_order_id).copied())
            .and_then(|id| cache.order(&id));
        let (cached_trades, cached_quantity) = cached_order
            .as_deref()
            .map_or_else(Default::default, cached_native_fill_coverage);

        let covered_quantity = fills_by_order
            .get(&order.venue_order_id)
            .into_iter()
            .flatten()
            .filter(|fill| !cached_trades.contains(&&fill.trade_id))
            .fold(cached_quantity, |quantity, fill| {
                quantity.saturating_add(fill.last_qty.raw())
            });

        covered_quantity >= order.filled_qty.raw()
    })
}

fn cached_native_fill_coverage(order: &OrderAny) -> (Vec<&TradeId>, QuantityRaw) {
    let events = order.events();

    // Cache replay can change the cumulative quantity used to generate an inferred ID.
    let unverified: AHashSet<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill)
                if fill.reconciliation
                    && is_inferred_reconciliation_trade_id_format(&fill.trade_id) =>
            {
                Some(fill.trade_id)
            }
            _ => None,
        })
        .collect();

    let mut trades = order.trade_ids();
    let quantity = order.filled_qty().raw();
    if unverified.is_empty() {
        return (trades, quantity);
    }

    trades.retain(|id| !unverified.contains(id));
    let mut fills = AHashMap::new();
    let mut voids = AHashMap::new();

    for event in events {
        match event {
            OrderEventAny::Filled(fill) if unverified.contains(&fill.trade_id) => {
                fills.entry(fill.trade_id).or_insert(fill.last_qty.raw());
            }
            OrderEventAny::FillVoided(void) if unverified.contains(&void.trade_id) => {
                voids.insert(void.trade_id, void.voided_qty.raw());
                trades.push(&void.trade_id);
            }
            _ => {}
        }
    }

    let quantity = fills.into_iter().fold(quantity, |quantity, (id, filled)| {
        let voided = voids.get(&id).copied().unwrap_or_default();
        quantity.saturating_sub(filled.saturating_sub(voided))
    });

    (trades, quantity)
}

impl ReconciliationOrderIdentity {
    fn merge(&mut self, other: Self) -> bool {
        if self.account_id != other.account_id
            || self
                .instrument_id
                .zip(other.instrument_id)
                .is_some_and(|(left, right)| left != right)
            || self
                .client_order_id
                .zip(other.client_order_id)
                .is_some_and(|(left, right)| left != right)
            || self
                .side
                .zip(other.side)
                .is_some_and(|(left, right)| left != right)
        {
            return false;
        }

        self.instrument_id = self.instrument_id.or(other.instrument_id);
        self.client_order_id = self.client_order_id.or(other.client_order_id);
        self.side = self.side.or(other.side);
        true
    }

    fn matches_cache(self, cache: &Cache, venue_order_id: VenueOrderId) -> bool {
        let indexed_id = cache.client_order_id(&venue_order_id).copied();

        if self
            .client_order_id
            .zip(indexed_id)
            .is_some_and(|(reported, indexed)| reported != indexed)
        {
            return false;
        }

        self.client_order_id
            .or(indexed_id)
            .and_then(|id| cache.order(&id))
            .is_none_or(|order| {
                self.instrument_id
                    .is_none_or(|id| id == order.instrument_id())
                    && self.side.is_none_or(|side| side == order.order_side())
                    && order.account_id().is_none_or(|id| id == self.account_id)
                    && order.venue_order_id().is_none_or(|id| id == venue_order_id)
            })
    }
}

fn option_order_groups(
    cache: &Cache,
    orders: &ReportRead<OrderStatusReport>,
    fills: &ReportRead<FillReport>,
) -> (
    AHashMap<VenueOrderId, ReconciliationOrderIdentity>,
    AHashSet<VenueOrderId>,
) {
    let evidence = orders
        .reports
        .iter()
        .map(|order| {
            (
                order.venue_order_id,
                ReconciliationOrderIdentity {
                    account_id: order.account_id,
                    instrument_id: Some(order.instrument_id),
                    client_order_id: order.client_order_id,
                    side: order.order_side,
                },
            )
        })
        .chain(fills.reports.iter().map(|fill| {
            (
                fill.venue_order_id,
                ReconciliationOrderIdentity {
                    account_id: fill.account_id,
                    instrument_id: Some(fill.instrument_id),
                    client_order_id: fill.client_order_id,
                    side: Some(fill.order_side),
                },
            )
        }));

    let option_orders: AHashSet<_> = evidence
        .clone()
        .filter_map(|(id, identity)| {
            identity
                .instrument_id
                .is_some_and(|instrument_id| {
                    BybitProductType::from_suffix(instrument_id.symbol.as_str())
                        == Some(BybitProductType::Option)
                })
                .then_some(id)
        })
        .collect();

    let mut identities = AHashMap::new();
    let mut conflicts = AHashSet::new();

    let evidence = evidence
        .chain(orders.order_identities.iter().copied())
        .chain(fills.order_identities.iter().copied());

    for (id, identity) in evidence.filter(|(id, _)| option_orders.contains(id)) {
        if !identities.entry(id).or_insert(identity).merge(identity) {
            conflicts.insert(id);
        }
    }

    conflicts.extend(
        identities
            .iter()
            .filter_map(|(&id, identity)| (!identity.matches_cache(cache, id)).then_some(id)),
    );
    (identities, conflicts)
}

struct SpotOrderIdentity {
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
    order_side: OrderSide,
    order_type: OrderType,
    init_event_id: UUID4,
    terms: OrderStateSnapshot,
    amended: bool,
}

impl SpotOrderIdentity {
    fn from_cache(core: &ExecutionClientCore, cache: &Cache, order: &OrderAny) -> Option<Self> {
        let client_order_id = order.client_order_id();
        let venue_order_id = order.venue_order_id()?;
        let instrument_id = order.instrument_id();
        let order_side = order.order_side();
        let order_type = order.order_type();

        if BybitProductType::from_suffix(instrument_id.symbol.as_str())
            != Some(BybitProductType::Spot)
            || trigger_direction(order_type, order_side, true).is_none()
            || order.account_id() != Some(core.account_id)
            || cache.client_id(&client_order_id) != Some(&core.client_id)
            || cache.venue_order_id(&client_order_id) != Some(&venue_order_id)
            || cache.client_order_id(&venue_order_id) != Some(&client_order_id)
            || order.init_event().reconciliation
            || !order.events_ref().iter().any(|event| {
                matches!(event,
                    OrderEventAny::Submitted(submitted)
                        if submitted.account_id == core.account_id
                            && submitted.instrument_id == instrument_id
                            && submitted.client_order_id == client_order_id
                )
            })
        {
            return None;
        }

        let mut terms =
            OrderStateSnapshot::new(order.quantity(), order.price(), order.trigger_price(), None);
        let amendment = order.events_ref().iter().rev().find_map(|event| {
            if let OrderEventAny::Updated(event) = event {
                Some(event)
            } else {
                None
            }
        });

        // Reconciliation can also synthesize quantity-only updates with local timestamps.
        if let Some(confirmed) = amendment.filter(|event| {
            event.reconciliation
                && event.venue_order_id == Some(venue_order_id)
                && event.account_id == Some(core.account_id)
                && event.instrument_id == instrument_id
                && event.quantity == terms.quantity
                && event.is_quote_quantity == order.is_quote_quantity()
                && (event.price.is_some() || event.trigger_price.is_some())
        }) {
            terms.ts_venue = Some(confirmed.ts_event);
            terms.ts_price = confirmed
                .price
                .filter(|price| Some(*price) == terms.price)
                .and(terms.ts_venue);
            terms.ts_trigger_price = confirmed
                .trigger_price
                .filter(|price| Some(*price) == terms.trigger_price)
                .and(terms.ts_venue);
        }

        Some(Self {
            instrument_id,
            venue_order_id,
            order_side,
            order_type,
            init_event_id: order.init_event().event_id,
            terms,
            amended: amendment.is_some(),
        })
    }

    fn matches_report(&self, account_id: AccountId, report: &OrderStatusReport) -> bool {
        report.account_id == account_id
            && self.instrument_id == report.instrument_id
            && self.venue_order_id == report.venue_order_id
            && Some(self.order_side) == report.order_side
    }
}

struct SpotOrderIdentities {
    account_id: AccountId,
    by_client_id: AHashMap<ClientOrderId, SpotOrderIdentity>,
    client_ids_by_venue_id: AHashMap<VenueOrderId, ClientOrderId>,
}

impl SpotOrderIdentities {
    fn from_cache(
        core: &ExecutionClientCore,
        state: &WsDispatchState,
        instrument_id: Option<InstrumentId>,
        include_spot: bool,
    ) -> Self {
        let mut identities = Self::new(core.account_id);
        if !include_spot {
            return identities;
        }

        let cache = core.cache();
        for order in cache.orders_refs(
            Some(&BYBIT_VENUE),
            instrument_id.as_ref(),
            None,
            Some(&core.account_id),
            None,
        ) {
            if let Some(identity) = SpotOrderIdentity::from_cache(core, &cache, &order) {
                identities.insert(state, order.client_order_id(), identity);
            }
        }

        identities
    }

    fn for_order(
        core: &ExecutionClientCore,
        state: &WsDispatchState,
        product_type: Option<BybitProductType>,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> Self {
        let mut identities = Self::new(core.account_id);

        if product_type == Some(BybitProductType::Spot) {
            let cache = core.cache();

            if let Some(client_order_id) = client_order_id
                .or_else(|| venue_order_id.and_then(|id| cache.client_order_id(&id).copied()))
                && let Some(order) = cache.order(&client_order_id)
                && let Some(identity) = SpotOrderIdentity::from_cache(core, &cache, &order)
            {
                identities.insert(state, client_order_id, identity);
            }
        }

        identities
    }

    fn new(account_id: AccountId) -> Self {
        Self {
            account_id,
            by_client_id: AHashMap::new(),
            client_ids_by_venue_id: AHashMap::new(),
        }
    }

    fn insert(
        &mut self,
        state: &WsDispatchState,
        client_order_id: ClientOrderId,
        mut identity: SpotOrderIdentity,
    ) {
        if let Some(snapshot) = state
            .order_snapshot(client_order_id, identity.venue_order_id)
            .ok()
            .flatten()
            .filter(|snapshot| identity.terms.matches_terms(snapshot))
        {
            identity.terms.merge_timestamps(&snapshot);
        }

        self.client_ids_by_venue_id
            .insert(identity.venue_order_id, client_order_id);
        self.by_client_id.insert(client_order_id, identity);
    }

    fn resolve(
        &self,
        order: &BybitOrder,
        account_id: AccountId,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<OrderType>> {
        let client_order_id = ClientOrderId::new_checked(order.order_link_id).ok();
        let venue_order_id = VenueOrderId::new_checked(order.order_id).ok();
        let indexed_client_id =
            venue_order_id.and_then(|id| self.client_ids_by_venue_id.get(&id).copied());
        let identity = client_order_id
            .and_then(|id| self.by_client_id.get(&id))
            .or_else(|| indexed_client_id.and_then(|id| self.by_client_id.get(&id)));

        let Some(identity) = identity else {
            return Ok(None);
        };

        anyhow::ensure!(
            account_id == self.account_id
                && instrument_id == identity.instrument_id
                && order.symbol.as_str() == extract_raw_symbol(instrument_id.symbol.as_str())
                && client_order_id == indexed_client_id
                && venue_order_id == Some(identity.venue_order_id)
                && order.side == BybitOrderSide::from(identity.order_side)
                && map_order_type(identity.order_type)
                    .is_ok_and(|(kind, conditional)| conditional && kind == order.order_type),
            "Bybit Spot order {} conflicts with its cached identity",
            order.order_id
        );

        Ok(Some(identity.order_type))
    }

    fn resolve_tracked(
        &self,
        state: &WsDispatchState,
        order: &BybitOrder,
        account_id: AccountId,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<OrderType>> {
        let Some(order_type) = self.resolve(order, account_id, instrument_id)? else {
            return Ok(None);
        };

        let client_order_id = ClientOrderId::new(order.order_link_id);
        let venue_order_id = VenueOrderId::new(order.order_id);
        let _guard = state.lock_order_lifecycle();
        let (current_venue, current_client) = state.order_binding(client_order_id, venue_order_id);
        let tracked = state.order_identities.get(&client_order_id);

        let matches_identity = tracked.as_ref().is_some_and(|identity| {
            identity.instrument_id == instrument_id
                && identity.order_type == order_type
                && BybitOrderSide::from(identity.order_side) == order.side
        });

        if current_venue.is_none()
            && current_client.is_none()
            && (tracked.is_none() || matches_identity)
        {
            return Ok(None);
        }

        anyhow::ensure!(
            current_venue == Some(venue_order_id)
                && current_client == Some(client_order_id)
                && matches_identity,
            "Bybit Spot order {venue_order_id} no longer matches its tracked identity"
        );
        Ok(Some(order_type))
    }

    fn finalize_projection(
        &self,
        core: &ExecutionClientCore,
        state: &WsDispatchState,
        report: &mut OrderStatusReport,
        fallback: &mut Option<Box<OrderStatusReport>>,
    ) -> anyhow::Result<bool> {
        match self.finalize_projected_terms(core, state, report) {
            Ok(()) => Ok(true),
            Err(e) => {
                let Some(fallback) = fallback.take() else {
                    return Err(e);
                };
                *report = *fallback;
                Ok(false)
            }
        }
    }

    fn finalize_projected_terms(
        &self,
        core: &ExecutionClientCore,
        state: &WsDispatchState,
        report: &mut OrderStatusReport,
    ) -> anyhow::Result<()> {
        let cache = core.cache();
        let order = report.client_order_id.and_then(|id| cache.order(&id));
        let current = order
            .as_ref()
            .and_then(|order| SpotOrderIdentity::from_cache(core, &cache, order));
        let recorded = report
            .client_order_id
            .and_then(|id| self.by_client_id.get(&id));

        let Some((mut current, recorded)) = current.zip(recorded).filter(|(identity, recorded)| {
            identity.init_event_id == recorded.init_event_id
                && identity.matches_report(core.account_id, report)
                && identity.order_type == report.order_type
        }) else {
            anyhow::bail!(
                "Bybit Spot order {} no longer matches its cached identity",
                report.venue_order_id,
            );
        };

        if state.discard_older_report_terms(report)? || !current.amended {
            return Ok(());
        }

        current.terms.merge_timestamps(&recorded.terms);
        current.terms.discard_older_report_terms(report);

        Ok(())
    }

    fn finalize_projections<T>(
        &self,
        core: &ExecutionClientCore,
        state: &WsDispatchState,
        reports: &mut Vec<T>,
        report_mut: impl Fn(&mut T) -> &mut OrderStatusReport,
        local_projections: &mut AHashMap<UUID4, Option<Box<OrderStatusReport>>>,
    ) -> anyhow::Result<bool> {
        if local_projections.is_empty() {
            return Ok(false);
        }

        let mut active_error = None;
        let mut historical_incomplete = false;
        reports.retain_mut(|item| {
            let report = report_mut(item);

            let Some(projection) = local_projections.get_mut(&report.report_id) else {
                return true;
            };

            match self.finalize_projection(core, state, report, projection) {
                Ok(_) => true,
                Err(e) if report.order_status.is_closed() => {
                    log::warn!("Bybit history is incomplete: {e:#}");
                    historical_incomplete = true;
                    false
                }
                Err(e) => {
                    active_error.get_or_insert(e);
                    true
                }
            }
        });

        active_error.map_or(Ok(historical_incomplete), Err)
    }
}

async fn collect_order_status_reports(
    http_client: &BybitHttpClient,
    account_id: AccountId,
    product_types: Vec<BybitProductType>,
    command: &GenerateOrderStatusReports,
    load_ids: Option<&[InstrumentId]>,
    validate_option_history: bool,
    resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
) -> anyhow::Result<ReportRead<OrderStatusReport>> {
    // Venue history windows filter creation time; reconciliation filters update time
    let history_window = (nanos_to_millis(command.start), nanos_to_millis(command.end));
    let mut read = ReportRead::new();
    let retain_option_duplicates = validate_option_history && command.start.is_some();

    for product_type in product_types {
        let retain_duplicate_identities =
            retain_option_duplicates && product_type == BybitProductType::Option;
        let fetched = http_client
            .request_order_status_reports_scoped(
                account_id,
                product_type,
                command.instrument_id,
                command.open_only,
                None,
                None,
                None,
                load_ids,
                history_window,
                retain_duplicate_identities,
                resolve_spot_order_type,
                None,
            )
            .await?;
        read.append(fetched);
    }

    Ok(read)
}

async fn collect_fill_reports(
    http_client: &BybitHttpClient,
    account_id: AccountId,
    product_types: Vec<BybitProductType>,
    command: &GenerateFillReports,
    load_ids: Option<&[InstrumentId]>,
    allow_incomplete_history: bool,
) -> anyhow::Result<ReportRead<FillReport>> {
    let mut read = ReportRead::new();

    for product_type in product_types {
        let order_id = command
            .venue_order_id
            .filter(|_| product_type == BybitProductType::Option);

        let fetched = http_client
            .request_fill_reports_scoped(
                account_id,
                product_type,
                command.instrument_id,
                order_id,
                nanos_to_millis(command.start),
                nanos_to_millis(command.end),
                None,
                load_ids,
                allow_incomplete_history,
            )
            .await?;
        read.append(fetched);
    }

    if let Some(venue_order_id) = command.venue_order_id {
        read.reports
            .retain(|report| report.venue_order_id == venue_order_id);
    }

    Ok(read)
}

async fn collect_position_status_reports(
    http_client: &BybitHttpClient,
    account_id: AccountId,
    product_types: Vec<BybitProductType>,
    instrument_id: Option<InstrumentId>,
    load_ids: Option<&[InstrumentId]>,
) -> anyhow::Result<Vec<PositionStatusReport>> {
    let mut reports = Vec::new();

    for product_type in product_types {
        if instrument_id.is_none()
            && !BybitExecutionClient::provides_bulk_position_coverage_for_product_type(product_type)
        {
            continue;
        }

        reports.extend(
            http_client
                .request_position_status_reports_scoped(
                    account_id,
                    product_type,
                    instrument_id,
                    load_ids,
                )
                .await?,
        );
    }

    Ok(reports)
}

async fn collect_quote_market_executions(
    http_client: &BybitHttpClient,
    state: &WsDispatchState,
    report: &OrderStatusReport,
) -> anyhow::Result<Vec<FillReport>> {
    if !state.needs_quote_market_executions(report) {
        return Ok(Vec::new());
    }

    request_quote_market_executions(http_client, report).await
}

async fn request_quote_market_executions(
    http_client: &BybitHttpClient,
    report: &OrderStatusReport,
) -> anyhow::Result<Vec<FillReport>> {
    let mut fills = http_client
        .request_fill_reports_scoped(
            report.account_id,
            BybitProductType::Spot,
            Some(report.instrument_id),
            Some(report.venue_order_id),
            None,
            None,
            None,
            None,
            false,
        )
        .await?
        .into_reports()?;

    for fill in &mut fills {
        anyhow::ensure!(
            quote_market_fill_matches(report, fill),
            "execution does not match Bybit quote market order {}",
            report.venue_order_id,
        );
        fill.client_order_id = report.client_order_id;
    }

    fills.sort_by_key(|fill| fill.ts_event);
    Ok(fills)
}

async fn complete_quote_market_mass_status(
    http_client: &BybitHttpClient,
    core: &ExecutionClientCore,
    order_reports: &mut [OrderStatusReport],
    fill_reports: &mut Vec<FillReport>,
) -> anyhow::Result<AHashSet<VenueOrderId>> {
    let mut verified_terminal = AHashSet::new();

    for report in order_reports {
        if report.order_status.is_closed() && report.order_status != OrderStatus::Filled {
            continue;
        }

        let order = {
            let cache = core.cache();
            report
                .client_order_id
                .and_then(|id| cache.order(&id))
                .filter(|order| {
                    order.instrument_id() == report.instrument_id
                        && order.account_id() == Some(report.account_id)
                        && report.order_side == Some(order.order_side())
                        && order
                            .venue_order_id()
                            .is_none_or(|id| id == report.venue_order_id)
                        && quote_market_initial_qty(order).is_some()
                })
                .map(|order| order.clone())
        };

        let Some(order) = order else {
            continue;
        };

        ensure_quote_history_is_native(&order)?;

        let covers = |report: &OrderStatusReport, fills: &[FillReport]| {
            quote_market_executions_cover(
                report,
                order.filled_qty(),
                order.trade_ids().into_iter().copied(),
                fills,
            )
        };

        if !covers(report, fill_reports) {
            let recovered = request_quote_market_executions(http_client, report).await?;
            if !covers(report, &recovered)
                && !report.order_status.is_closed()
                && let Some(current) = http_client
                    .query_order(
                        report.account_id,
                        BybitProductType::Spot,
                        report.instrument_id,
                        report.client_order_id,
                        Some(report.venue_order_id),
                    )
                    .await?
                && current.venue_order_id == report.venue_order_id
                && current.client_order_id == report.client_order_id
                && current.instrument_id == report.instrument_id
                && current.order_side == report.order_side
                && current.order_status == OrderStatus::Filled
            {
                *report = current;
            }

            anyhow::ensure!(
                covers(report, &recovered),
                "Bybit quote market order {} has incomplete execution history",
                report.venue_order_id,
            );
            fill_reports.retain(|fill| fill.venue_order_id != report.venue_order_id);
            fill_reports.extend(recovered);
        }

        anyhow::ensure!(
            report.order_status == OrderStatus::Filled
                || order.is_quote_quantity() && report.filled_qty < order.quantity(),
            "Bybit quote market order {} is waiting for an authoritative terminal quantity",
            report.venue_order_id,
        );

        anyhow::ensure!(
            order.filled_qty() <= report.filled_qty,
            "Bybit quote market order {} has a stale startup snapshot",
            report.venue_order_id,
        );

        report.quantity = if report.order_status == OrderStatus::Filled {
            verified_terminal.insert(report.venue_order_id);
            report.filled_qty
        } else {
            order.quantity()
        };
    }

    Ok(verified_terminal)
}

fn restore_filled_quote_market_order(
    core: &ExecutionClientCore,
    state: &WsDispatchState,
    report: &OrderStatusReport,
) -> bool {
    let cache = core.cache();
    let order = report.client_order_id.and_then(|id| cache.order(&id));
    if let Some(order) = order
        && order.status() == OrderStatus::Filled
        && order.is_quote_quantity()
        && order.filled_qty() == report.filled_qty
        && cache
            .client_id(&order.client_order_id())
            .is_none_or(|id| *id == core.client_id)
        && let Some(quote_qty) = quote_market_initial_qty(&order)
    {
        state.restore_quote_market_order(&order, quote_qty);
        return true;
    }

    false
}

fn restore_quote_market_orders(
    core: &ExecutionClientCore,
    state: &WsDispatchState,
    load_ids: Option<&[InstrumentId]>,
) -> anyhow::Result<()> {
    let cache = core.cache();
    let account = Some(&core.account_id);
    let orders = cache
        .orders_open_refs(Some(&BYBIT_VENUE), None, None, account, None)
        .into_iter()
        .chain(cache.orders_inflight_refs(Some(&BYBIT_VENUE), None, None, account, None));

    for order in orders {
        if let Some(quote_qty) = quote_market_initial_qty(&order)
            && instrument_in_scope(order.instrument_id(), load_ids)
            && cache
                .client_id(&order.client_order_id())
                .is_none_or(|id| *id == core.client_id)
        {
            ensure_quote_history_is_native(&order)?;
            state.restore_quote_market_order(&order, quote_qty);
        }
    }

    Ok(())
}

fn quote_market_initial_qty(order: &OrderAny) -> Option<Quantity> {
    if order.order_type() != OrderType::Market
        || BybitProductType::from_suffix(order.symbol().as_str()) != Some(BybitProductType::Spot)
    {
        return None;
    }

    match order.events().first() {
        Some(OrderEventAny::Initialized(init)) if init.quote_quantity => Some(init.quantity),
        _ => None,
    }
}

fn ensure_quote_history_is_native(order: &OrderAny) -> anyhow::Result<()> {
    let inferred = inferred_reconciliation_trade_ids(order)?;
    anyhow::ensure!(
        inferred.is_empty(),
        "Bybit quote market order {} contains inferred fills {inferred:?}; reconcile the cached order against venue executions before startup",
        order.client_order_id(),
    );
    Ok(())
}

fn older_working_report(
    core: &ExecutionClientCore,
    state: &WsDispatchState,
    report: OrderStatusReport,
) -> Option<OrderStatusReport> {
    if state.tracks_quote_market_order(&report) {
        return None;
    }

    let order = core
        .cache()
        .cached_order_for_runtime_report(
            report.client_order_id,
            report.venue_order_id,
            report.account_id,
            report.instrument_id,
        )
        .ok()?;

    order
        .is_none_or(|order| {
            order.account_id() == Some(report.account_id)
                && order.venue_order_id() == Some(report.venue_order_id)
                && order.is_open()
                && order.status() == report.order_status
                && order.quantity() == report.quantity
                && order.filled_qty() == report.filled_qty
                && !should_reconciliation_update(&order, &report)
        })
        .then_some(report)
}

fn cache_reconciliation_order_identity(
    account_id: AccountId,
    core: Option<&ExecutionClientCore>,
    state: &WsDispatchState,
    report: &OrderStatusReport,
    classified_locally: bool,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    emitter: &ExecutionEventEmitter,
) -> anyhow::Result<()> {
    let _guard = state.lock_order_lifecycle();

    if classified_locally {
        state.validate_report_binding(report)?;
    }

    let Some(client_order_id) = report.client_order_id else {
        if state.fast_execution
            && has_pending_fast_execution(report.venue_order_id, state)
            && let Some(instrument) = instruments.get(&report.instrument_id.symbol.inner())
        {
            drain_pending_fast_executions(
                report.venue_order_id,
                instrument,
                account_id,
                report.ts_init,
                state,
                emitter,
            );
        }

        return Ok(());
    };

    if report.order_status.is_closed() && report.order_status != OrderStatus::Filled {
        state.retire_amend_refusals(client_order_id);
    }

    if !state.fast_execution {
        if report.order_status.is_closed() {
            cleanup_terminal_when_ready(client_order_id, report.filled_qty, state);
        } else if let Some(identity) = restore_cached_order(core, state, client_order_id, report) {
            state.order_identities.insert(client_order_id, identity);
        }

        return Ok(());
    }

    reconcile_fast_order_report(
        account_id,
        client_order_id,
        core,
        report,
        instruments,
        state,
        emitter,
    );
    Ok(())
}

fn reconcile_fast_order_report(
    account_id: AccountId,
    client_order_id: ClientOrderId,
    core: Option<&ExecutionClientCore>,
    report: &OrderStatusReport,
    instruments: &AHashMap<Ustr, InstrumentAny>,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let closed = report.order_status.is_closed();
    let has_pending = has_pending_fast_execution(report.venue_order_id, state);
    if (!closed || has_pending)
        && let Some(identity) = restore_cached_order(core, state, client_order_id, report)
    {
        state
            .order_identities
            .entry(client_order_id)
            .or_insert(identity);
    }

    if state.order_identities.contains_key(&client_order_id) {
        record_venue_order_id(client_order_id, report.venue_order_id, state);
    }

    if let Some(instrument) = instruments.get(&report.instrument_id.symbol.inner()) {
        drain_pending_fast_executions(
            report.venue_order_id,
            instrument,
            account_id,
            report.ts_init,
            state,
            emitter,
        );
    }

    if closed && cached_order_has_terminal_quantity(core, client_order_id, report.filled_qty) {
        cleanup_terminal(client_order_id, state);
        return;
    }

    if closed && state.order_identities.contains_key(&client_order_id) {
        cleanup_terminal_when_ready(client_order_id, report.filled_qty, state);
    }
}

fn restore_cached_order(
    core: Option<&ExecutionClientCore>,
    state: &WsDispatchState,
    client_order_id: ClientOrderId,
    report: &OrderStatusReport,
) -> Option<OrderIdentity> {
    let core = core?;
    let cache = core.cache();
    let order = cache.order(&client_order_id)?;

    let quote_replay = report.order_status == OrderStatus::PartiallyFilled
        && order.status() == OrderStatus::Filled
        && quote_market_initial_qty(&order).is_some();

    if !quote_replay
        && (state.order_was_terminal(client_order_id)
            || (!report.order_status.is_closed() && order.is_closed()))
    {
        return None;
    }

    let spot_stop = TRIGGERABLE_ORDER_TYPES.contains(&order.order_type())
        && BybitProductType::from_suffix(order.symbol().as_str()) == Some(BybitProductType::Spot);
    let spot_identity = SpotOrderIdentity::from_cache(core, &cache, &order);

    if order.ts_accepted().is_some() {
        let cached_amendment = spot_identity
            .as_ref()
            .filter(|identity| identity.amended)
            .map(|identity| &identity.terms);
        state.seed_reconciled_order_snapshot(&order, report, cached_amendment);
        state.insert_accepted(client_order_id);

        if spot_stop
            && (order.is_triggered() == Some(true)
                || order.filled_qty().is_positive()
                || report.order_status == OrderStatus::Triggered
                || report.filled_qty.is_positive())
        {
            state.insert_triggered(client_order_id);
        }
    } else if spot_stop {
        state.seed_restored_order_snapshot(&order, report.ts_last);
    }

    if !state.fast_execution {
        record_restored_spot_order_id(
            core.account_id,
            state,
            client_order_id,
            spot_identity,
            report,
        );
    }

    Some(OrderIdentity {
        instrument_id: report.instrument_id,
        strategy_id: order.strategy_id(),
        order_side: order.order_side(),
        order_type: order.order_type(),
        venue_position_id: report.venue_position_id,
    })
}

fn record_restored_spot_order_id(
    account_id: AccountId,
    state: &WsDispatchState,
    client_order_id: ClientOrderId,
    identity: Option<SpotOrderIdentity>,
    report: &OrderStatusReport,
) {
    if let Some(identity) = identity.filter(|identity| identity.matches_report(account_id, report))
    {
        record_venue_order_id_if_consistent(client_order_id, identity.venue_order_id, state);
    }
}

fn cached_order_has_terminal_quantity(
    core: Option<&ExecutionClientCore>,
    client_order_id: ClientOrderId,
    terminal_qty: Quantity,
) -> bool {
    let Some(core) = core else {
        return false;
    };

    core.cache()
        .order(&client_order_id)
        .is_some_and(|order| order.is_closed() && order.filled_qty() >= terminal_qty)
}

#[cfg(test)]
#[path = "../tests/integration/exec_client.rs"]
mod exec_client_tests;

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use axum::{
        Json, Router,
        extract::{
            Query,
            ws::{Message, WebSocket, WebSocketUpgrade},
        },
        http::Uri,
        routing::{MethodRouter, get, post},
    };
    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        clock::VirtualClock,
        live::runner::set_exec_event_sender,
        messages::{
            ExecutionEvent,
            execution::{
                BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder,
                ExecutionReport, GeneratePositionStatusReportsBuilder, ModifyOrder, SubmitOrder,
                SubmitOrderList, TradingCommand,
            },
        },
        msgbus::{
            TypedIntoHandler,
            switchboard::{MessagingSwitchboard, get_event_order_topic},
        },
        testing::{wait_until, wait_until_async},
    };
    use nautilus_core::{Params, UUID4};
    use nautilus_execution::{engine::ExecutionEngine, reconciliation::reconcile_order_report};
    use nautilus_live::{
        ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
        manager::{ExecutionManager, ExecutionManagerConfig},
        runner::AsyncRunner,
        testing::ExecutionHarness,
    };
    use nautilus_model::{
        accounts::{AccountAny, MarginAccount},
        enums::{AccountType, OrderSide, OrderStatus, PositionSide, TimeInForce, TriggerType},
        events::{AccountState, OrderEventAny, OrderTriggered, OrderUpdated},
        fees::MakerTakerFeeRates,
        identifiers::{
            ClientOrderId, OrderListId, PositionId, StrategyId, TradeId, TraderId, VenueOrderId,
        },
        instruments::stubs::crypto_perpetual_ethusdt,
        orders::{OrderList, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Money, Quantity},
    };
    use nautilus_testkit::clock::with_clock_hold;
    use nautilus_trading::strategy::Strategy;
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        common::{
            consts::{BYBIT_CLIENT_ID, BYBIT_VENUE},
            enums::{
                BybitMarketUnit, BybitOrderType, BybitStopOrderType, BybitTimeInForce,
                BybitTriggerDirection,
            },
            parse::{
                parse_inverse_instrument, parse_linear_instrument, parse_option_instrument,
                parse_spot_instrument,
            },
            testing::{eth_option_definition, load_test_json},
        },
        http::models::{
            BybitInstrumentInverseResponse, BybitInstrumentLinearResponse,
            BybitInstrumentSpotResponse,
        },
        websocket::messages::{BybitWsAccountExecutionMsg, BybitWsAccountOrderMsg, BybitWsMessage},
    };

    fn cache_fee_rates(client: &BybitExecutionClient, instrument_id: InstrumentId) {
        client.dispatch_state.fee_rates.insert(
            instrument_id,
            MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006)),
        );
    }

    fn test_execution_client() -> (BybitExecutionClient, Rc<RefCell<Cache>>) {
        let config = BybitExecutionClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            ..Default::default()
        };

        test_execution_client_with_config(config)
    }

    fn test_execution_client_with_config(
        config: BybitExecutionClientConfig,
    ) -> (BybitExecutionClient, Rc<RefCell<Cache>>) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *BYBIT_CLIENT_ID,
            *BYBIT_VENUE,
            OmsType::Netting,
            AccountId::from("BYBIT-001"),
            AccountType::Margin,
            None,
            cache.clone(),
        );

        (BybitExecutionClient::new(core, config).unwrap(), cache)
    }

    const AUTH_ACCEPTED: &str = "ws_auth_success.json";
    const AUTH_REJECTED: &str = "ws_auth_failure.json";

    #[derive(Debug, PartialEq, Eq)]
    enum StartupSocketEvent {
        Login,
        Subscribe { topic: String, authenticated: bool },
        Amend(serde_json::Value),
        Closed,
    }

    struct StartupSocket {
        reply: tokio::sync::watch::Sender<Option<&'static str>>,
        events: tokio::sync::mpsc::UnboundedReceiver<(usize, StartupSocketEvent)>,
    }

    struct StartupClient {
        client: BybitExecutionClient,
        cache: Rc<RefCell<Cache>>,
        socket_registry: SocketReconnectRegistry,
        private: StartupSocket,
        trade: StartupSocket,
        requests: tokio::sync::mpsc::UnboundedReceiver<&'static str>,
        server: tokio::task::JoinHandle<()>,
    }

    impl StartupSocket {
        fn route(reply: Option<&'static str>) -> (MethodRouter, Self) {
            let (reply, replies) = tokio::sync::watch::channel(reply);
            let (events, rx) = tokio::sync::mpsc::unbounded_channel();
            let connections = Arc::new(AtomicUsize::new(0));

            let route = get(move |ws: WebSocketUpgrade| async move {
                let connection = connections.fetch_add(1, Ordering::Relaxed);
                ws.on_upgrade(move |socket| {
                    serve_startup_socket(socket, replies, events, connection)
                })
            });

            (route, Self { reply, events: rx })
        }

        async fn next_event(&mut self) -> StartupSocketEvent {
            self.next_connection_event().await.1
        }

        async fn next_connection_event(&mut self) -> (usize, StartupSocketEvent) {
            tokio::time::timeout(Duration::from_secs(15), self.events.recv())
                .await
                .expect("expected a startup WebSocket event before the test deadline")
                .unwrap()
        }

        async fn expect_subscriptions(&mut self) {
            let mut topics = AHashSet::from_iter(["order", "execution", "position", "wallet"]);
            while !topics.is_empty() {
                let event = self.next_event().await;

                let StartupSocketEvent::Subscribe {
                    topic,
                    authenticated: true,
                } = event
                else {
                    panic!("Expected authenticated subscription, found {event:?}");
                };

                topics.remove(topic.as_str());
            }
        }
    }

    async fn serve_startup_socket(
        mut socket: WebSocket,
        mut replies: tokio::sync::watch::Receiver<Option<&'static str>>,
        events: tokio::sync::mpsc::UnboundedSender<(usize, StartupSocketEvent)>,
        connection: usize,
    ) {
        let mut login_pending = false;
        let mut authenticated = false;

        loop {
            tokio::select! {
                message = socket.recv() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        match value["op"].as_str() {
                            Some("auth") => {
                                login_pending = true;
                                events.send((connection, StartupSocketEvent::Login)).unwrap();
                            }
                            Some("subscribe") => {
                                let topic = value["args"][0].as_str().unwrap().to_owned();
                                let event = StartupSocketEvent::Subscribe { topic, authenticated };
                                events.send((connection, event)).unwrap();
                            }
                            Some("order.amend" | "order.amend-batch") => {
                                events.send((connection, StartupSocketEvent::Amend(value))).unwrap();
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    _ => {}
                },
                fixture = async { replies.wait_for(Option::is_some).await.ok().and_then(|reply| *reply) }, if login_pending => {
                    let Some(fixture) = fixture else {
                        break;
                    };
                    let payload = load_test_json(fixture);
                    if socket.send(Message::Text(payload.into())).await.is_err() {
                        break;
                    }
                    login_pending = false;
                    authenticated = fixture == AUTH_ACCEPTED;
                }
            }
        }

        let _ = events.send((connection, StartupSocketEvent::Closed));
    }

    async fn startup_client(
        config: BybitExecutionClientConfig,
        private_reply: Option<&'static str>,
        trade_reply: Option<&'static str>,
    ) -> StartupClient {
        let (private_route, private) = StartupSocket::route(private_reply);
        let (trade_route, trade) = StartupSocket::route(trade_reply);
        let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut router = Router::new()
            .route("/v5/private", private_route)
            .route("/v5/trade", trade_route);

        for (path, fixture) in [
            (
                "/v5/market/instruments-info",
                "http_get_instruments_linear.json",
            ),
            ("/v5/account/fee-rate", "http_get_fee_rate.json"),
            ("/v5/account/info", "http_get_account_info.json"),
            ("/v5/account/wallet-balance", "http_get_wallet_balance.json"),
        ] {
            let body = load_test_json(fixture);
            let requests = requests.clone();

            let route = get(move || async move {
                if matches!(path, "/v5/account/info" | "/v5/account/wallet-balance") {
                    requests.send(path).unwrap();
                }

                body
            });

            router = router.route(path, route);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let config = BybitExecutionClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            product_types: vec![BybitProductType::Linear],
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_private: Some(format!("ws://{addr}/v5/private")),
            base_url_ws_trade: Some(format!("ws://{addr}/v5/trade")),
            ..config
        };

        let socket_registry = SocketReconnectRegistry::default();
        let (client, cache) = socket_registry.scope(|| test_execution_client_with_config(config));

        StartupClient {
            client,
            cache,
            socket_registry,
            private,
            trade,
            requests: rx,
            server,
        }
    }

    fn register_startup_account(cache: &RefCell<Cache>, account_id: AccountId) {
        let account = AccountState::new(
            account_id,
            AccountType::Margin,
            vec![],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(MarginAccount::new(account, true)))
            .unwrap();
    }

    // Unanswered cases must fail before the 5s default authentication timeout
    #[rstest]
    #[case::private_rejected(false, Some(AUTH_REJECTED), 30, 15)]
    #[case::private_unanswered(false, None, 1, 4)]
    #[case::trade_rejected(true, Some(AUTH_REJECTED), 30, 15)]
    #[case::trade_unanswered(true, None, 1, 4)]
    #[tokio::test]
    async fn test_execution_startup_rolls_back_failed_authentication(
        #[case] trade_fails: bool,
        #[case] failed_reply: Option<&'static str>,
        #[case] auth_timeout_secs: u64,
        #[case] startup_timeout_secs: u64,
    ) {
        let (private_reply, trade_reply) = if trade_fails {
            (Some(AUTH_ACCEPTED), failed_reply)
        } else {
            (failed_reply, Some(AUTH_ACCEPTED))
        };

        let config = BybitExecutionClientConfig {
            auth_timeout_secs: Some(auth_timeout_secs),
            ..Default::default()
        };

        let StartupClient {
            mut client,
            cache,
            mut private,
            mut trade,
            mut requests,
            server,
            ..
        } = startup_client(config, private_reply, trade_reply).await;
        register_startup_account(&cache, client.core.account_id);

        if trade_fails {
            client
                .ws_private
                .set_auth_wait_timeout(Duration::from_secs(15));
        }

        let result = {
            let startup = client.connect();
            pin_mut!(startup);
            tokio::select! {
                biased;
                () = async {
                    assert_eq!(private.next_event().await, StartupSocketEvent::Login);

                    if trade_fails {
                        assert_eq!(trade.next_event().await, StartupSocketEvent::Login);
                    }
                } => {}
                result = &mut startup => panic!("Startup completed before the required logins: {result:?}"),
            }

            tokio::time::timeout(Duration::from_secs(startup_timeout_secs), startup)
                .await
                .expect("startup must honor the configured authentication timeout")
        };

        let socket = if trade_fails { "trade" } else { "private" };
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("failed to authenticate Bybit {socket} WebSocket"),
        );
        assert!(!client.is_connected());
        assert!(client.ws_private.is_closed());
        assert!(client.ws_trade.is_closed());
        assert!(!client.session_tasks.is_open());
        assert!(!client.pending_tasks.is_open());
        assert!(client.session_tasks.is_empty());
        assert!(client.pending_tasks.is_empty());
        assert!(requests.is_empty());

        if trade_fails {
            assert_eq!(trade.next_event().await, StartupSocketEvent::Closed);

            loop {
                let event = private.next_event().await;

                if !matches!(
                    event,
                    StartupSocketEvent::Subscribe {
                        authenticated: true,
                        ..
                    }
                ) {
                    assert_eq!(event, StartupSocketEvent::Closed);
                    break;
                }
            }
        } else {
            assert!(trade.events.is_empty());
            assert_eq!(private.next_event().await, StartupSocketEvent::Closed);
        }

        private.reply.send_replace(Some(AUTH_ACCEPTED));
        trade.reply.send_replace(Some(AUTH_ACCEPTED));
        client
            .ws_private
            .set_auth_wait_timeout(Duration::from_secs(15));
        client
            .ws_trade
            .set_auth_wait_timeout(Duration::from_secs(15));
        tokio::time::timeout(Duration::from_secs(30), client.connect())
            .await
            .unwrap()
            .unwrap();
        assert!(client.is_connected());
        assert_eq!(private.next_event().await, StartupSocketEvent::Login);
        assert_eq!(trade.next_event().await, StartupSocketEvent::Login);
        assert_eq!(requests.try_recv().unwrap(), "/v5/account/info");
        assert_eq!(requests.try_recv().unwrap(), "/v5/account/wallet-balance");
        client.disconnect().await.unwrap();
        assert!(!client.is_connected());
        server.abort();
    }

    #[rstest]
    #[case::mainnet(BybitEnvironment::Mainnet)]
    #[case::demo(BybitEnvironment::Demo)]
    #[tokio::test]
    async fn test_execution_startup_waits_for_authentication(
        #[case] environment: BybitEnvironment,
    ) {
        let config = BybitExecutionClientConfig {
            environment,
            auth_timeout_secs: Some(10),
            ..Default::default()
        };

        let StartupClient {
            mut client,
            cache,
            mut private,
            mut trade,
            mut requests,
            server,
            ..
        } = startup_client(config, None, None).await;
        register_startup_account(&cache, client.core.account_id);

        {
            let startup = client.connect();
            pin_mut!(startup);
            tokio::select! {
                result = &mut startup => panic!("Startup completed before the required logins: {result:?}"),
                () = async {
                    assert_eq!(private.next_event().await, StartupSocketEvent::Login);
                    assert!(private.events.is_empty());
                    assert!(trade.events.is_empty());
                    private.reply.send_replace(Some(AUTH_ACCEPTED));

                    if environment != BybitEnvironment::Demo {
                        assert_eq!(trade.next_event().await, StartupSocketEvent::Login);
                        assert!(requests.is_empty());
                        trade.reply.send_replace(Some(AUTH_ACCEPTED));
                    }
                } => {}
            }
            startup.await.unwrap();
        }

        assert!(client.is_connected());
        private.expect_subscriptions().await;
        assert_eq!(requests.try_recv().unwrap(), "/v5/account/info");
        assert_eq!(requests.try_recv().unwrap(), "/v5/account/wallet-balance");
        assert!(trade.events.is_empty());
        client.disconnect().await.unwrap();
        assert!(!client.is_connected());
        server.abort();
    }

    #[rstest]
    #[case::private(false, "Bybit private WebSocket unavailable at startup completion")]
    #[case::trade(true, "Bybit trade WebSocket unavailable at startup completion")]
    #[tokio::test]
    async fn test_execution_startup_requires_live_authenticated_sockets_at_completion(
        #[case] stop_trade: bool,
        #[case] expected_error: &str,
    ) {
        let StartupClient {
            mut client,
            cache,
            private: _private,
            trade: _trade,
            mut requests,
            server,
            ..
        } = startup_client(
            BybitExecutionClientConfig {
                auth_timeout_secs: Some(15),
                ..Default::default()
            },
            Some(AUTH_ACCEPTED),
            Some(AUTH_ACCEPTED),
        )
        .await;
        let account_id = client.core.account_id;

        let ws_client = if stop_trade {
            client.ws_trade.clone()
        } else {
            client.ws_private.clone()
        };

        let result = tokio::time::timeout(Duration::from_secs(30), async {
            let startup = client.connect();
            pin_mut!(startup);
            tokio::select! {
                result = &mut startup => panic!("Startup completed before registering the account: {result:?}"),
                () = async {
                    assert_eq!(requests.recv().await.unwrap(), "/v5/account/info");
                    assert_eq!(requests.recv().await.unwrap(), "/v5/account/wallet-balance");
                    assert!(ws_client.is_active());
                    ws_client.begin_shutdown();
                    register_startup_account(&cache, account_id);
                } => {}
            }
            startup.await
        })
        .await
        .unwrap();

        assert_eq!(result.unwrap_err().to_string(), expected_error);
        assert!(!client.is_connected());
        assert!(client.ws_private.is_closed());
        assert!(client.ws_trade.is_closed());
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_execution_startup_rejects_a_replaced_connection() {
        let StartupClient {
            mut client,
            cache,
            socket_registry,
            mut private,
            trade: _trade,
            mut requests,
            server,
        } = startup_client(
            BybitExecutionClientConfig {
                auth_timeout_secs: Some(15),
                ..Default::default()
            },
            Some(AUTH_ACCEPTED),
            Some(AUTH_ACCEPTED),
        )
        .await;
        let client_id = client.core.client_id;
        let account_id = client.core.account_id;

        let result = tokio::time::timeout(Duration::from_secs(30), async {
            let startup = client.connect();
            pin_mut!(startup);
            tokio::select! {
                result = &mut startup => panic!("Startup completed before registering the account: {result:?}"),
                () = async {
                    let (initial, event) = private.next_connection_event().await;
                    assert_eq!(event, StartupSocketEvent::Login);
                    private.expect_subscriptions().await;
                    assert_eq!(requests.recv().await.unwrap(), "/v5/account/info");
                    assert_eq!(requests.recv().await.unwrap(), "/v5/account/wallet-balance");

                    private.reply.send_replace(None);
                    let handle = socket_registry.handle(client_id, Ustr::from("bybit-user-streams")).unwrap();
                    assert_eq!(handle.request_reconnect(), SocketReconnectRequestOutcome::Accepted);
                    loop {
                        let (connection, event) = private.next_connection_event().await;
                        if connection != initial + 1 {
                            continue;
                        }
                        match event {
                            StartupSocketEvent::Login => {
                                private.reply.send_replace(Some(AUTH_ACCEPTED));
                            }
                            StartupSocketEvent::Subscribe { authenticated: true, .. } => break,
                            _ => {}
                        }
                    }
                    register_startup_account(&cache, account_id);
                } => {}
            }
            startup.await
        })
        .await
        .unwrap();

        assert_eq!(
            result.unwrap_err().to_string(),
            "Bybit private WebSocket unavailable at startup completion",
        );
        assert!(!client.is_connected());
        assert!(client.ws_private.is_closed());
        assert!(client.ws_trade.is_closed());
        server.abort();
    }

    #[rstest]
    #[case::revised_tick("BTCUSDT", true)]
    #[case::new_listing("NEWUSDT", false)]
    fn test_execution_instrument_update_reaches_running_dispatch(
        #[case] symbol: &str,
        #[case] already_listed: bool,
    ) {
        let (mut client, _) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let running_lookup = client.http_client.instruments_cache.clone();
        let mut current = crypto_perpetual_ethusdt();
        current.id = InstrumentId::from(format!("{symbol}-LINEAR.BYBIT").as_str());
        current.price_precision = 6;
        current.price_increment = Price::from("0.000001");
        if already_listed {
            let mut previous = current.clone();
            previous.price_precision = 5;
            previous.price_increment = Price::from("0.00001");
            client.http_client.cache_instrument(previous.into());
        }

        let instrument_id = current.id;
        client.on_instrument(current.into());

        let json = load_test_json("ws_account_order.json");
        let mut wire_order: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        wire_order.data[0].symbol = Ustr::from(symbol);
        wire_order.data[0].price = "0.005159".to_owned();
        dispatch_ws_message(
            &BybitWsMessage::AccountOrder(wire_order),
            client.core.account_id,
            &running_lookup.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = rx.try_recv().unwrap() else {
            panic!("expected an order report");
        };

        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.price, Some(Price::from("0.005159")));
        assert_eq!(report.price.unwrap().precision, 6);
        let json = load_test_json("ws_account_execution.json");
        let mut wire_fill: BybitWsAccountExecutionMsg = serde_json::from_str(&json).unwrap();
        wire_fill.data[0].symbol = Ustr::from(symbol);
        wire_fill.data[0].exec_price = "0.005159".to_owned();
        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(wire_fill),
            client.core.account_id,
            &running_lookup.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.try_recv().unwrap() else {
            panic!("expected a fill report");
        };

        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.last_px, Price::from("0.005159"));
        assert_eq!(fill.last_px.precision, 6);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_execution_option_price_steps_reject_stale_definitions() {
        let (mut client, _) = test_execution_client();
        client.config.product_types = vec![BybitProductType::Option];
        let previous = eth_option_definition();
        let mut changed = previous.clone();
        let steps = changed.price_filter.tick_size_step.as_mut().unwrap();
        steps[0].max = "4".to_string();
        steps[1].min = "4".to_string();
        let price = Some(Price::from("4.79"));

        let ts = UnixNanos::new(1);
        let initial = parse_option_instrument(&previous, ts, ts).unwrap();
        let instrument_id = initial.id();
        client.on_instrument(initial);
        client
            .http_client
            .validate_order_price(BybitProductType::Option, instrument_id, price)
            .unwrap();

        for (time, definition) in [(2, &changed), (4, &changed), (3, &previous)] {
            let ts = UnixNanos::new(time);
            let instrument = parse_option_instrument(definition, ts, ts).unwrap();
            client.on_instrument(instrument);
        }

        let error = client
            .http_client
            .validate_order_price(BybitProductType::Option, instrument_id, price)
            .unwrap_err();
        let definition = client
            .http_client
            .get_instrument(&instrument_id.symbol.inner())
            .unwrap();

        assert_eq!(definition.ts_init(), UnixNanos::new(4));
        assert_eq!(definition.price_precision(), 2);
        assert_eq!(
            error.to_string(),
            "Bybit option price 4.79 must be a multiple of tick size 0.1"
        );
    }

    #[rstest]
    fn test_option_order_list_rejects_mixed_symbols_with_iv() {
        let (mut client, cache) = test_execution_client();
        client.config.product_types = vec![BybitProductType::Option];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        let trader_id = client.core.trader_id;
        let strategy_id = StrategyId::from("OPTION-001");
        let eth = InstrumentId::from("ETH-24SEP27-7000-C-USDT-OPTION.BYBIT");
        let btc = InstrumentId::from("BTC-25DEC26-47500-P-USDT-OPTION.BYBIT");
        let eth_order = ClientOrderId::from("eth-iv");
        let btc_order = ClientOrderId::from("btc-iv");
        let mut inits = Vec::new();

        for (instrument_id, order_id) in [(eth, eth_order), (btc, btc_order)] {
            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(order_id)
                .quantity(Quantity::from("0.5"))
                .price(Price::from("5.01"))
                .build();
            inits.push(order.init_event().clone());
            cache
                .borrow_mut()
                .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
                .unwrap();
        }

        let ts = UnixNanos::default();
        let order_list_id = OrderListId::from("option-iv-list");

        let list = OrderList::new(
            order_list_id,
            eth,
            strategy_id,
            vec![eth_order, btc_order],
            ts,
        );

        let params = Params::new([("order_iv".to_string(), serde_json::json!("0.5"))].into());

        let command = SubmitOrderList::new(
            trader_id,
            Some(*BYBIT_CLIENT_ID),
            strategy_id,
            list,
            inits,
            None,
            None,
            Some(params),
            UUID4::new(),
            ts,
            None,
            None,
        );

        client.submit_order_list(command).unwrap();

        let denied = [eth_order, btc_order].map(|order_id| {
            let ExecutionEvent::Order(OrderEventAny::Denied(event)) = events.try_recv().unwrap()
            else {
                panic!("expected local denial for {order_id}");
            };

            assert_eq!(event.client_order_id, order_id);
            event.reason
        });

        assert_eq!(
            denied[0].as_str(),
            OrderDeniedReason::OrderListDenied { order_list_id }.to_string()
        );
        assert!(denied[1].contains("Bybit option batch instrument BTC-25DEC26-47500-P-USDT-OPTION.BYBIT must match ETH-24SEP27-7000-C-USDT-OPTION.BYBIT"));
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    fn test_option_price_amend_requires_cached_instrument() {
        let (mut client, _) = test_execution_client();
        client.config.product_types = vec![BybitProductType::Option];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        let instrument_id = InstrumentId::from("ETH-24SEP27-7000-C-USDT-OPTION.BYBIT");
        let order_id = ClientOrderId::from("unloaded-option-amend");
        let command_id = UUID4::new();

        let command = ModifyOrder::new(
            client.core.trader_id,
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("OPTION-001"),
            instrument_id,
            order_id,
            None,
            None,
            Some(Price::from("4.79")),
            None,
            command_id,
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.modify_order(command).unwrap();

        let ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) = events.try_recv().unwrap()
        else {
            panic!("expected a local denial when the option definition is missing");
        };

        assert_eq!(event.client_order_id, order_id);
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.causation_id, Some(command_id));
        let expected =
            format!("load the Bybit option instrument {instrument_id} before sending a price");
        assert_eq!(event.reason.as_str(), expected);
    }

    async fn wait_for_spawned_tasks(client: &BybitExecutionClient) {
        wait_until_async(
            || async { client.pending_tasks.all_finished() },
            Duration::from_secs(15),
        )
        .await;
    }

    fn assert_next_submitted(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        client_order_id: ClientOrderId,
    ) {
        let event = rx.try_recv().expect("expected OrderSubmitted event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(ref submitted)) if submitted.client_order_id == client_order_id),
            "expected OrderSubmitted for {client_order_id}, was {event:?}",
        );
    }

    fn assert_next_rejected(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        client_order_id: ClientOrderId,
    ) {
        let event = rx.try_recv().expect("expected OrderRejected event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(ref rejected))
                if rejected.client_order_id == client_order_id),
            "expected OrderRejected for {client_order_id}, was {event:?}",
        );
    }

    fn assert_next_cancel_denied(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        client_order_id: ClientOrderId,
    ) {
        let event = rx.try_recv().expect("expected OrderCancelDenied event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::CancelDenied(ref rejected))
                if rejected.client_order_id == client_order_id),
            "expected OrderCancelDenied for {client_order_id}, was {event:?}",
        );
    }

    fn assert_next_modify_denied(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        client_order_id: ClientOrderId,
    ) {
        let event = rx.try_recv().expect("expected OrderModifyDenied event");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(ref rejected))
                if rejected.client_order_id == client_order_id),
            "expected OrderModifyDenied for {client_order_id}, was {event:?}",
        );
    }

    fn cancel_command(client_order_id: ClientOrderId) -> CancelOrder {
        CancelOrder::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
            client_order_id,
            Some(VenueOrderId::from("venue-cancel-1")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    }

    fn modify_command(client_order_id: ClientOrderId, params: Option<Params>) -> ModifyOrder {
        ModifyOrder::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
            client_order_id,
            Some(VenueOrderId::from("venue-modify-1")),
            Some(Quantity::from("1")),
            Some(Price::from("10001.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            params,
            None,
            None,
        )
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_cancel_http_failure_classification_matches_policy() {
        let venue_reject = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: 110001,
            message: "Order does not exist".to_string(),
        });
        assert_eq!(
            classify_cancel_http_failure(&venue_reject),
            CommandFailure::VenueRejected(venue_reject.to_string()),
        );

        let rate_limit = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: 10006,
            message: "Too many visits".to_string(),
        });
        assert_eq!(
            classify_cancel_http_failure(&rate_limit),
            CommandFailure::Ambiguous(rate_limit.to_string()),
        );
        assert!(submit_rejection_reason(&rate_limit).is_none());

        let post_lookup = anyhow::Error::from(BybitCancelOrderError::PostCancelLookup {
            source: anyhow::anyhow!("history lookup failed"),
        });
        assert_eq!(
            classify_cancel_http_failure(&post_lookup),
            CommandFailure::Ambiguous(post_lookup.to_string()),
        );

        let transport = anyhow::Error::from(BybitHttpError::NetworkError(
            "connection closed".to_string(),
        ));
        assert_eq!(
            classify_cancel_http_failure(&transport),
            CommandFailure::Ambiguous(transport.to_string()),
        );
    }

    #[rstest]
    #[case::window_start(4, 0)]
    #[case::window_end(5, 30)]
    fn test_repay_blackout_rejection_publishes_failed_result_inside_window(
        #[case] minute: u64,
        #[case] second: u64,
    ) {
        let now_ns = UnixNanos::from((100 * 3600 + minute * 60 + second) * 1_000_000_000);

        let result = BybitExecutionClient::repay_blackout_rejection("ETH", Some("0.500"), now_ns)
            .expect("expected a rejection inside the blackout window");

        assert_eq!(result.coin, "ETH");
        assert_eq!(result.amount.as_deref(), Some("0.500"));
        assert!(!result.success);
        assert_eq!(result.result_status, "FAIL");
        assert!(
            result
                .message
                .starts_with("Bybit repay blackout window (mm:04:00-mm:05:30 UTC); retry after ")
        );
        assert!(result.message.contains(":05:31"), "was {}", result.message);
        assert_eq!(result.ts_event, now_ns);
        assert_eq!(result.ts_init, now_ns);
    }

    #[rstest]
    #[case::before_window(3, 59)]
    #[case::after_window(5, 31)]
    #[case::mid_hour(30, 0)]
    fn test_repay_blackout_rejection_allows_repayment_outside_window(
        #[case] minute: u64,
        #[case] second: u64,
    ) {
        let now_ns = UnixNanos::from((100 * 3600 + minute * 60 + second) * 1_000_000_000);

        let result = BybitExecutionClient::repay_blackout_rejection("ETH", None, now_ns);

        assert!(result.is_none());
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_modify_http_failure_classification_matches_policy() {
        let venue_reject = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: 110003,
            message: "Order price exceeds allowable range".to_string(),
        });
        assert_eq!(
            classify_modify_http_failure(&venue_reject),
            CommandFailure::VenueRejected(venue_reject.to_string()),
        );

        let server_error = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: 10016,
            message: "Server error".to_string(),
        });
        assert_eq!(
            classify_modify_http_failure(&server_error),
            CommandFailure::Ambiguous(server_error.to_string()),
        );

        let post_lookup = anyhow::Error::from(BybitModifyOrderError::PostModifyLookup {
            source: anyhow::anyhow!("realtime lookup failed"),
        });
        assert_eq!(
            classify_modify_http_failure(&post_lookup),
            CommandFailure::Ambiguous(post_lookup.to_string()),
        );

        let status = anyhow::Error::from(BybitHttpError::UnexpectedStatus {
            status: 503,
            body: "service unavailable".to_string(),
        });
        assert_eq!(
            classify_modify_http_failure(&status),
            CommandFailure::Ambiguous(status.to_string()),
        );
    }

    #[rstest]
    #[case::visits(10006)]
    #[case::frequency_protection(10429)]
    fn test_rate_limit_http_order_failures_stay_ambiguous(#[case] code: i32) {
        let error = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: code,
            message: "Too many visits".to_string(),
        });

        let expected = CommandFailure::Ambiguous(error.to_string());

        assert_eq!(classify_cancel_http_failure(&error), expected);
        assert_eq!(classify_modify_http_failure(&error), expected);
        assert!(submit_rejection_reason(&error).is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ws_cancel_queue_failure_emits_cancel_denied() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();
        let client_order_id = ClientOrderId::from("O-CANCEL-WS-FAIL");

        client
            .cancel_order(cancel_command(client_order_id))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_next_cancel_denied(&mut rx, client_order_id);
    }

    #[rstest]
    #[tokio::test]
    async fn test_ws_modify_queue_failure_emits_modify_denied() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();
        let client_order_id = ClientOrderId::from("O-MODIFY-WS-FAIL");

        client
            .modify_order(modify_command(client_order_id, None))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_next_modify_denied(&mut rx, client_order_id);
    }

    #[rstest]
    #[tokio::test]
    async fn test_http_cancel_local_validation_failure_emits_cancel_denied() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.config.environment = BybitEnvironment::Demo;

        client
            .cancel_order(cancel_command(ClientOrderId::from(
                "O-CANCEL-LOCAL-VALIDATION",
            )))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_next_cancel_denied(&mut rx, ClientOrderId::from("O-CANCEL-LOCAL-VALIDATION"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_modify_local_validation_failure_emits_modify_denied() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let params =
            Params::new([("order_iv".to_string(), serde_json::json!({ "bad": true }))].into());

        client
            .modify_order(modify_command(
                ClientOrderId::from("O-MODIFY-LOCAL-VALIDATION"),
                Some(params),
            ))
            .unwrap();

        assert_next_modify_denied(&mut rx, ClientOrderId::from("O-MODIFY-LOCAL-VALIDATION"));
    }

    #[rstest]
    #[case::spot_plain(BybitProductType::Spot, false, false)]
    #[case::spot_reduce_only(BybitProductType::Spot, true, false)]
    #[case::spot_margin_reduce_only(BybitProductType::Spot, true, true)]
    #[case::linear_reduce_only(BybitProductType::Linear, true, false)]
    #[case::inverse_reduce_only(BybitProductType::Inverse, true, false)]
    #[case::option_reduce_only(BybitProductType::Option, true, false)]
    #[tokio::test]
    async fn test_submit_order_reduce_only_by_product(
        #[case] product_type: BybitProductType,
        #[case] reduce_only: bool,
        #[case] leverage: bool,
        #[values(BybitEnvironment::Demo, BybitEnvironment::Testnet)] environment: BybitEnvironment,
        #[values(false, true)] list: bool,
    ) {
        assert_reduce_only_submission(environment, product_type, reduce_only, leverage, list, None)
            .await;
    }

    #[rstest]
    #[case::spot(BybitProductType::Spot, "ETHUSDT-LINEAR.BYBIT")]
    #[case::linear(BybitProductType::Linear, "BTCUSDT-SPOT.BYBIT")]
    #[tokio::test]
    async fn test_submit_order_list_reduce_only_uses_selected_product(
        #[case] product_type: BybitProductType,
        #[case] leg_instrument_id: &str,
        #[values(BybitEnvironment::Demo, BybitEnvironment::Testnet)] environment: BybitEnvironment,
    ) {
        let leg_instrument_id = InstrumentId::from(leg_instrument_id);
        assert_reduce_only_submission(
            environment,
            product_type,
            true,
            false,
            true,
            Some(leg_instrument_id),
        )
        .await;
    }

    async fn assert_reduce_only_submission(
        environment: BybitEnvironment,
        product_type: BybitProductType,
        reduce_only: bool,
        leverage: bool,
        list: bool,
        leg_instrument_id: Option<InstrumentId>,
    ) {
        use serde_json::{Value, json};

        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let router = submit_order_routes(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let config = BybitExecutionClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            environment,
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws_trade: Some(format!("ws://{addr}/v5/trade")),
            max_retries: 0,
            ..Default::default()
        };

        let (mut client, cache) = test_execution_client_with_config(config);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        if environment == BybitEnvironment::Testnet {
            let epoch = client.ws_trade.connect_with_epoch().await.unwrap();
            client
                .ws_trade
                .require_authenticated_on(&epoch)
                .await
                .unwrap();
        }

        let ts = UnixNanos::default();
        let (instrument_id, price) = cache_submit_order_instrument(&client, product_type, ts);

        let list_id = OrderListId::from("OL-REDUCE-ONLY");
        let command_id = UUID4::new();
        let mut orders = Vec::new();

        let legs = [
            ("leg-control", instrument_id),
            ("leg-test", leg_instrument_id.unwrap_or(instrument_id)),
        ];

        for (cid, leg_instrument_id) in legs.into_iter().skip(usize::from(!list)) {
            let client_order_id = ClientOrderId::from(cid);
            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(client.core.trader_id)
                .instrument_id(leg_instrument_id)
                .client_order_id(client_order_id)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("1"))
                .price(price)
                .reduce_only(cid == "leg-test" && reduce_only)
                .build();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            orders.push(order);
        }

        let params =
            leverage.then(|| Params::new([("is_leverage".to_string(), json!(true))].into()));
        let order = orders.last().unwrap();
        let trader_id = order.trader_id();
        let strategy_id = order.strategy_id();
        let client_order_ids: Vec<_> = orders.iter().map(Order::client_order_id).collect();

        if list {
            let order_list = OrderList::new(
                list_id,
                instrument_id,
                strategy_id,
                client_order_ids.clone(),
                ts,
            );

            let inits = orders
                .iter()
                .map(|order| order.init_event().clone())
                .collect();

            let command = SubmitOrderList::new(
                trader_id,
                Some(*BYBIT_CLIENT_ID),
                strategy_id,
                order_list,
                inits,
                None,
                None,
                params,
                command_id,
                ts,
                None,
                None,
            );

            client.submit_order_list(command).unwrap();
        } else {
            let mut command = SubmitOrder::from_order(
                order,
                trader_id,
                Some(*BYBIT_CLIENT_ID),
                None,
                command_id,
                ts,
            );
            command.params = params;
            client.submit_order(command).unwrap();
        }

        if product_type.is_spot() && reduce_only {
            assert_submit_order_denials(&mut events, &orders, list_id, command_id);
            assert!(client.pending_tasks.is_empty());
            assert!(client.dispatch_state.order_identities.is_empty());
            assert!(client.dispatch_state.pending_requests.is_empty());
            assert_eq!(
                requests.try_recv().unwrap_err(),
                tokio::sync::mpsc::error::TryRecvError::Empty
            );
        } else {
            for cid in &client_order_ids {
                assert_next_submitted(&mut events, *cid);
            }

            let bodies =
                receive_submit_order_requests(&mut requests, environment, product_type, list).await;
            assert_eq!(bodies.len(), client_order_ids.len());

            for (body, cid) in bodies.iter().zip(client_order_ids) {
                assert_eq!(body["orderLinkId"], cid.as_str());
                assert_eq!(
                    body["symbol"],
                    extract_raw_symbol(instrument_id.symbol.as_str())
                );
                assert_eq!(
                    body.get("reduceOnly"),
                    (cid.as_str() == "leg-test" && reduce_only).then_some(&Value::Bool(true))
                );
            }
        }

        wait_for_spawned_tasks(&client).await;

        if environment == BybitEnvironment::Testnet {
            client.ws_trade.close().await.unwrap();
        }

        server.abort();
    }

    fn assert_submit_order_denials(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        orders: &[OrderAny],
        list_id: OrderListId,
        command_id: UUID4,
    ) {
        for order in orders {
            let cid = order.client_order_id();
            let reason = if cid.as_str() == "leg-test" {
                "UNSUPPORTED_REDUCE_ONLY".to_string()
            } else {
                format!("ORDER_LIST_DENIED: {list_id}")
            };

            assert_next_order_denied(events, order, &reason, command_id);
        }

        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    fn assert_next_order_denied(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        order: &OrderAny,
        reason: &str,
        command_id: UUID4,
    ) {
        let event = events.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Denied(event)) = event else {
            panic!("expected OrderDenied before submission, was {event:?}");
        };

        assert_eq!(event.client_order_id, order.client_order_id());
        assert_eq!(event.trader_id, order.trader_id());
        assert_eq!(event.strategy_id, order.strategy_id());
        assert_eq!(event.instrument_id, order.instrument_id());
        assert_eq!(event.causation_id, Some(command_id));
        assert_eq!(event.reason.as_str(), reason);
    }

    fn submit_order_routes(tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>) -> Router {
        use serde_json::{Value, json};

        let http_tx = tx.clone();
        Router::new()
            .route(
                "/v5/order/create",
                post(move |Json(order): Json<Value>| async move {
                    http_tx.send(order).unwrap();
                    Json(json!({"retCode": 10001, "retMsg": "fixture rejection", "result": {}}))
                }),
            )
            .route(
                "/v5/trade",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(Message::Text(text))) = socket.recv().await {
                            let frame: Value = serde_json::from_str(&text).unwrap();
                            match frame["op"].as_str() {
                                Some("auth") => socket
                                    .send(Message::Text(load_test_json(AUTH_ACCEPTED).into()))
                                    .await
                                    .unwrap(),
                                Some("order.create" | "order.create-batch") => {
                                    tx.send(frame).unwrap();
                                }
                                _ => {}
                            }
                        }
                    })
                }),
            )
    }

    fn cache_submit_order_instrument(
        client: &BybitExecutionClient,
        product_type: BybitProductType,
        ts: UnixNanos,
    ) -> (InstrumentId, Price) {
        match product_type {
            BybitProductType::Spot => (cache_spot_instrument(client), Price::from("49000.2")),
            BybitProductType::Linear => {
                let mut instrument = crypto_perpetual_ethusdt();
                instrument.id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
                let id = instrument.id;
                client.http_client.cache_instrument(instrument.into());
                (id, Price::from("3600.1"))
            }
            BybitProductType::Inverse => {
                let response: BybitInstrumentInverseResponse =
                    serde_json::from_str(&load_test_json("http_get_instruments_inverse.json"))
                        .unwrap();
                let instrument =
                    parse_inverse_instrument(&response.result.list[0], ts, ts).unwrap();
                let id = instrument.id();
                client.http_client.cache_instrument(instrument);
                (id, Price::from("49000.2"))
            }
            BybitProductType::Option => {
                let instrument = parse_option_instrument(&eth_option_definition(), ts, ts).unwrap();
                let id = instrument.id();
                client.http_client.cache_instrument(instrument);
                (id, Price::from("4.8"))
            }
        }
    }

    async fn receive_submit_order_requests(
        requests: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        environment: BybitEnvironment,
        product_type: BybitProductType,
        list: bool,
    ) -> Vec<serde_json::Value> {
        let receive = async {
            let first = requests.recv().await.unwrap();

            if environment == BybitEnvironment::Demo {
                let mut bodies = vec![first];
                if list {
                    bodies.push(requests.recv().await.unwrap());
                }

                for body in &bodies {
                    assert_eq!(body["category"], product_type.as_str());
                }

                bodies
            } else if list {
                assert_eq!(first["op"], "order.create-batch");
                assert_eq!(first["args"][0]["category"], product_type.as_str());
                first["args"][0]["request"].as_array().unwrap().clone()
            } else {
                assert_eq!(first["op"], "order.create");
                let arg = &first["args"][0];
                assert_eq!(arg["category"], product_type.as_str());
                vec![arg.clone()]
            }
        };

        tokio::time::timeout(Duration::from_secs(15), receive)
            .await
            .unwrap()
    }

    #[rstest]
    #[case::missing_take_profit(
        &[("tp_trigger_price", "51000")],
        "VALIDATION_FAILED: TP override fields require 'take_profit' to be set"
    )]
    #[case::unsupported_bbo(
        &[("bbo_side_type", "Queue"), ("bbo_level", "1")],
        "VALIDATION_FAILED: `bbo_side_type` and `bbo_level` are only supported for Bybit linear and inverse products"
    )]
    #[case::unsupported_demo_trigger(
        &[("take_profit", "51000"), ("tp_trigger_price", "50999")],
        "UNSUPPORTED_TP_SL: TP/SL trigger prices are not supported in demo mode"
    )]
    #[tokio::test]
    async fn test_submit_order_reduce_only_preserves_parameter_denial(
        #[case] fields: &[(&str, &str)],
        #[case] reason: &str,
    ) {
        let (mut client, cache) = test_execution_client();
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.config.environment = BybitEnvironment::Demo;
        let instrument_id = InstrumentId::from("BTCUSDT-SPOT.BYBIT");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(client.core.trader_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .price(Price::from("49000.1"))
            .quantity(Quantity::from("0.02"))
            .reduce_only(true)
            .build();
        let command_id = UUID4::new();
        let ts = UnixNanos::default();
        let mut command = SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(*BYBIT_CLIENT_ID),
            None,
            command_id,
            ts,
        );
        let fields = fields
            .iter()
            .map(|&(key, value)| (key.to_owned(), serde_json::json!(value)));
        command.params = Some(Params::new(fields.collect()));
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        client.submit_order(command).unwrap();

        assert_next_order_denied(&mut events, &order, reason, command_id);
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(client.pending_tasks.is_empty());
    }

    #[rstest]
    #[case(OrderType::Limit, false, false)]
    #[case(OrderType::Limit, true, false)]
    #[case(OrderType::Market, false, false)]
    #[case(OrderType::StopLimit, false, false)]
    #[case(OrderType::StopMarket, false, false)]
    #[case(OrderType::LimitIfTouched, false, false)]
    #[case(OrderType::MarketIfTouched, false, false)]
    #[case::spot_reduce_only(OrderType::Limit, false, true)]
    #[tokio::test]
    async fn test_submit_order_unsupported_time_in_force_denied(
        #[case] order_type: OrderType,
        #[case] post_only: bool,
        #[case] reduce_only: bool,
        #[values(
            BybitEnvironment::Demo,
            BybitEnvironment::Mainnet,
            BybitEnvironment::Testnet
        )]
        environment: BybitEnvironment,
        #[values(TimeInForce::Day, TimeInForce::AtTheOpen, TimeInForce::AtTheClose)]
        time_in_force: TimeInForce,
    ) {
        let (mut client, cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.config.environment = environment;
        let client_order_id = ClientOrderId::from("O-TIF-DENIED");

        let instrument_id = if reduce_only {
            InstrumentId::from("BTCUSDT-SPOT.BYBIT")
        } else {
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT")
        };

        let order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.02"))
            .price(Price::from("10000.00"))
            .trigger_price(Price::from("10000.00"))
            .time_in_force(time_in_force)
            .post_only(post_only)
            .reduce_only(reduce_only)
            .build();

        let command_id = UUID4::new();

        let command = SubmitOrder::new(
            order.trader_id(),
            Some(*BYBIT_CLIENT_ID),
            order.strategy_id(),
            instrument_id,
            client_order_id,
            order.init_event().clone(),
            None,
            None,
            None,
            command_id,
            UnixNanos::default(),
            None,
            None,
        );
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let ts_before = client.clock.get_time_ns();

        client.submit_order(command).unwrap();

        let ts_after = client.clock.get_time_ns();

        let ExecutionEvent::Order(OrderEventAny::Denied(event)) = rx.try_recv().unwrap() else {
            panic!("Expected OrderDenied before submission");
        };

        assert_eq!(event.trader_id, TraderId::from("TESTER-001"));
        assert_eq!(event.strategy_id, StrategyId::from("S-001"));
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(
            event.reason.as_str(),
            format!("UNSUPPORTED_TIME_IN_FORCE: {time_in_force}")
        );
        assert!(event.ts_event >= ts_before && event.ts_event <= ts_after);
        assert_eq!(event.ts_init, event.ts_event);
        assert_eq!(event.causation_id, Some(command_id));
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(client.pending_tasks.is_empty());
        assert!(client.dispatch_state.order_identities.is_empty());
        assert!(client.dispatch_state.order_snapshots.is_empty());
        assert!(client.dispatch_state.pending_requests.is_empty());
    }

    #[rstest]
    #[case(OrderType::Limit, false, false)]
    #[case(OrderType::Limit, true, false)]
    #[case(OrderType::Market, false, false)]
    #[case::spot_reduce_only(OrderType::Limit, false, true)]
    #[tokio::test]
    async fn test_submit_order_list_unsupported_time_in_force_denied(
        #[case] order_type: OrderType,
        #[case] post_only: bool,
        #[case] reduce_only: bool,
        #[values(
            BybitEnvironment::Demo,
            BybitEnvironment::Mainnet,
            BybitEnvironment::Testnet
        )]
        environment: BybitEnvironment,
        #[values(TimeInForce::Day, TimeInForce::AtTheOpen, TimeInForce::AtTheClose)]
        time_in_force: TimeInForce,
    ) {
        let (mut client, cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.config.environment = environment;

        let instrument_id = if reduce_only {
            InstrumentId::from("BTCUSDT-SPOT.BYBIT")
        } else {
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT")
        };

        let client_order_ids = [
            ClientOrderId::from("O-TIF-VALID"),
            ClientOrderId::from("O-TIF-DENIED"),
        ];
        let mut inits = Vec::new();

        for (cid, tif) in client_order_ids
            .into_iter()
            .zip([TimeInForce::Gtc, time_in_force])
        {
            let order = OrderTestBuilder::new(order_type)
                .instrument_id(instrument_id)
                .client_order_id(cid)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("0.03"))
                .price(Price::from("12000.00"))
                .time_in_force(tif)
                .post_only(post_only)
                .reduce_only(reduce_only)
                .build();
            inits.push(order.init_event().clone());
            cache
                .borrow_mut()
                .add_order(order, None, None, false)
                .unwrap();
        }

        let list_id = OrderListId::from("OL-TIF-DENIED");

        let order_list = OrderList::new(
            list_id,
            instrument_id,
            StrategyId::from("S-001"),
            client_order_ids.to_vec(),
            UnixNanos::default(),
        );

        let command_id = UUID4::new();

        let command = SubmitOrderList::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            order_list,
            inits,
            None,
            None,
            None,
            command_id,
            UnixNanos::default(),
            None,
            None,
        );
        let ts_before = client.clock.get_time_ns();

        client.submit_order_list(command).unwrap();

        let ts_after = client.clock.get_time_ns();

        for (cid, reason) in client_order_ids.into_iter().zip([
            format!("ORDER_LIST_DENIED: {list_id}"),
            format!("UNSUPPORTED_TIME_IN_FORCE: {time_in_force}"),
        ]) {
            let ExecutionEvent::Order(OrderEventAny::Denied(event)) = rx.try_recv().unwrap() else {
                panic!("Expected OrderDenied before any list leg submission");
            };

            assert_eq!(event.trader_id, TraderId::from("TESTER-001"));
            assert_eq!(event.strategy_id, StrategyId::from("S-001"));
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.client_order_id, cid);
            assert_eq!(event.reason.as_str(), reason);
            assert!(event.ts_event >= ts_before && event.ts_event <= ts_after);
            assert_eq!(event.ts_init, event.ts_event);
            assert_eq!(event.causation_id, Some(command_id));
        }

        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(client.pending_tasks.is_empty());
        assert!(client.dispatch_state.order_identities.is_empty());
        assert!(client.dispatch_state.order_snapshots.is_empty());
        assert!(client.dispatch_state.pending_requests.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_ws_submit_queue_failure_emits_order_rejected() {
        let (mut client, cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let client_order_id = ClientOrderId::from("O-WS-SEND-FAIL");
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("10000.00"))
            .build();
        let init = order.init_event().clone();
        let trader_id = order.trader_id();
        let strategy_id = order.strategy_id();

        cache
            .borrow_mut()
            .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();

        let command = SubmitOrder::new(
            trader_id,
            Some(*BYBIT_CLIENT_ID),
            strategy_id,
            instrument_id,
            client_order_id,
            init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None, // correlation_id
            None, // causation_id
        );

        client.submit_order(command).unwrap();

        assert_next_submitted(&mut rx, client_order_id);
        wait_for_spawned_tasks(&client).await;

        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert!(
            !client
                .dispatch_state
                .order_snapshots
                .contains_key(&client_order_id)
        );
        assert_next_rejected(&mut rx, client_order_id);
    }

    #[rstest]
    #[tokio::test]
    async fn test_ws_submit_order_list_queue_failure_emits_order_rejected() {
        let (mut client, cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let strategy_id = StrategyId::from("S-001");
        let client_order_id_1 = ClientOrderId::from("O-WS-LIST-SEND-FAIL-1");
        let client_order_id_2 = ClientOrderId::from("O-WS-LIST-SEND-FAIL-2");

        let mut builder_1 = OrderTestBuilder::new(OrderType::Limit);
        let order_1 = builder_1
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id_1)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("10000.00"))
            .build();
        let init_1 = order_1.init_event().clone();
        let trader_id = order_1.trader_id();

        let mut builder_2 = OrderTestBuilder::new(OrderType::Limit);
        let order_2 = builder_2
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id_2)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1"))
            .price(Price::from("10001.00"))
            .build();
        let init_2 = order_2.init_event().clone();

        cache
            .borrow_mut()
            .add_order(order_1, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order_2, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();

        let order_list = OrderList::new(
            OrderListId::from("OL-WS-SEND-FAIL"),
            instrument_id,
            strategy_id,
            vec![client_order_id_1, client_order_id_2],
            UnixNanos::default(),
        );
        let command = SubmitOrderList::new(
            trader_id,
            Some(*BYBIT_CLIENT_ID),
            strategy_id,
            order_list,
            vec![init_1, init_2],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None, // correlation_id
            None, // causation_id
        );

        client.submit_order_list(command).unwrap();

        assert_next_submitted(&mut rx, client_order_id_1);
        assert_next_submitted(&mut rx, client_order_id_2);
        wait_for_spawned_tasks(&client).await;

        for client_order_id in [client_order_id_1, client_order_id_2] {
            assert!(
                !client
                    .dispatch_state
                    .order_identities
                    .contains_key(&client_order_id)
            );
            assert!(
                !client
                    .dispatch_state
                    .order_snapshots
                    .contains_key(&client_order_id)
            );
            assert_next_rejected(&mut rx, client_order_id);
        }
    }

    fn sample_order_status_report(
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
        order_status: OrderStatus,
        venue_position_id: Option<PositionId>,
    ) -> OrderStatusReport {
        let mut report = OrderStatusReport::new(
            AccountId::from("BYBIT-001"),
            instrument_id,
            Some(client_order_id),
            VenueOrderId::from("BYBIT-ORDER-001"),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            order_status,
            Quantity::from("1"),
            Quantity::from("0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        report.venue_position_id = venue_position_id;
        report
    }

    #[rstest]
    fn test_cache_reconciliation_order_identity_caches_and_clears_hedge_report() {
        let (client, cache) = test_execution_client();
        let client_order_id = ClientOrderId::from("O-HEDGE-RECON");
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let venue_position_id = PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG");
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("10000.00"))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let report = sample_order_status_report(
            client_order_id,
            instrument_id,
            OrderStatus::Accepted,
            Some(venue_position_id),
        );
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &report,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        {
            let identity = client
                .dispatch_state
                .order_identities
                .get(&client_order_id)
                .unwrap();
            assert_eq!(identity.instrument_id, instrument_id);
            assert_eq!(identity.strategy_id, order.strategy_id());
            assert_eq!(identity.order_side, order.order_side());
            assert_eq!(identity.order_type, order.order_type());
            assert_eq!(identity.venue_position_id, Some(venue_position_id));
        }

        let terminal_report = sample_order_status_report(
            client_order_id,
            instrument_id,
            OrderStatus::Filled,
            Some(venue_position_id),
        );
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &terminal_report,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        assert!(
            client
                .dispatch_state
                .order_identities
                .get(&client_order_id)
                .is_none()
        );
    }

    #[rstest]
    fn test_cache_reconciliation_order_identity_defers_fast_terminal_cleanup() {
        let (mut client, cache) = test_execution_client();
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let client_order_id = ClientOrderId::from("O-FAST-RECON");
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.5"))
            .price(Price::from("10000.00"))
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let accepted =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Accepted, None);
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &accepted,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );
        let mut terminal =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Filled, None);
        terminal.filled_qty = Quantity::from("0.5");

        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &terminal,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        assert!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert_eq!(
            *client
                .dispatch_state
                .terminal_order_quantities
                .get(&client_order_id)
                .unwrap(),
            Quantity::from("0.5")
        );
        assert_eq!(
            client
                .dispatch_state
                .order_venue_ids
                .get(&client_order_id)
                .map(|id| *id),
            Some(terminal.venue_order_id)
        );
    }

    #[rstest]
    #[case::nonterminal(true)]
    #[case::terminal_cached_order(false)]
    fn test_cache_reconciliation_recovers_fast_fill_without_recreating_state(
        #[case] recover_open: bool,
    ) {
        let (mut client, cache) = test_execution_client();
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument.clone());
        client.http_client.instruments_cache.store(instruments);
        let client_order_id = ClientOrderId::from("O-FAST-DRAIN");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.5"))
            .price(Price::from("3000.00"))
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let accepted =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Accepted, None);
        cache_fee_rates(&client, instrument_id);
        let json = crate::common::testing::load_test_json("ws_account_execution_fast.json");
        let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
            serde_json::from_str(&json).unwrap();
        fast.data[0].category = BybitProductType::Linear;
        fast.data[0].symbol = Ustr::from("ETHUSDT");
        fast.data[0].order_id = accepted.venue_order_id.as_str().into();
        fast.data[0].order_link_id = Ustr::from("");
        fast.data[0].exec_price = "3000.00".to_string();
        fast.data[0].exec_qty = "0.5".to_string();
        dispatch_ws_message(
            &crate::websocket::messages::BybitWsMessage::AccountExecutionFast(fast),
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
        assert!(rx.try_recv().is_err());
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert!(
            client
                .http_client
                .instruments_cache
                .contains_key(&instrument_id.symbol.inner())
        );

        if recover_open {
            cache_reconciliation_order_identity(
                client.core.account_id,
                Some(&client.core),
                &client.dispatch_state,
                &accepted,
                &client.http_client.instruments_cache.load(),
                &client.emitter,
            );

            assert!(matches!(
                rx.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Accepted(_))
            ));

            match rx.try_recv().unwrap() {
                ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                    assert_eq!(report.client_order_id, Some(client_order_id));
                    assert_eq!(report.last_qty, Quantity::from("0.5"));
                }
                other => panic!("Expected FillReport, found {other:?}"),
            }

            assert!(rx.try_recv().is_err());
        }

        let order = cache.borrow().order(&client_order_id).unwrap().clone();
        let accepted_event =
            TestOrderEventStubs::accepted(&order, client.core.account_id, accepted.venue_order_id);
        cache.borrow_mut().update_order(&accepted_event).unwrap();
        let order = cache.borrow().order(&client_order_id).unwrap().clone();
        let filled = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("rest-fill-1")),
            None,
            Some(Price::from("3000.00")),
            Some(Quantity::from("0.5")),
            None,
            None,
            None,
            Some(client.core.account_id),
        );
        cache.borrow_mut().update_order(&filled).unwrap();
        let mut terminal = accepted;
        terminal.order_status = OrderStatus::Filled;
        terminal.filled_qty = Quantity::from("0.5");

        for _ in 0..2 {
            cache_reconciliation_order_identity(
                client.core.account_id,
                Some(&client.core),
                &client.dispatch_state,
                &terminal,
                &client.http_client.instruments_cache.load(),
                &client.emitter,
            );
        }

        if !recover_open {
            match rx.try_recv().unwrap() {
                ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                    assert_eq!(report.client_order_id, Some(client_order_id));
                    assert_eq!(report.last_qty, Quantity::from("0.5"));
                }
                other => panic!("Expected FillReport, found {other:?}"),
            }
        }

        assert!(rx.try_recv().is_err());
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert!(
            !client
                .dispatch_state
                .order_venue_ids
                .contains_key(&client_order_id)
        );
        assert!(
            !client
                .dispatch_state
                .venue_order_ids
                .contains_key(&terminal.venue_order_id)
        );
        assert!(
            !client
                .dispatch_state
                .terminal_order_quantities
                .contains_key(&client_order_id)
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_teardown_flushes_pending_fast_execution() {
        let (mut client, _cache) = test_execution_client();
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        client.http_client.instruments_cache.store(instruments);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        cache_fee_rates(&client, instrument_id);
        let json = crate::common::testing::load_test_json("ws_account_execution_fast.json");
        let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
            serde_json::from_str(&json).unwrap();
        fast.data[0].category = BybitProductType::Linear;
        fast.data[0].symbol = Ustr::from("ETHUSDT");
        fast.data[0].order_id = Ustr::from("BYBIT-ORDER-001");
        fast.data[0].order_link_id = Ustr::from("");
        fast.data[0].exec_price = "3000.00".to_string();
        fast.data[0].exec_qty = "0.5".to_string();
        dispatch_ws_message(
            &crate::websocket::messages::BybitWsMessage::AccountExecutionFast(fast),
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
        assert!(rx.try_recv().is_err());

        client.teardown_partial_connect().await.unwrap();

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.client_order_id, None);
                assert_eq!(report.last_qty, Quantity::from("0.5"));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_refresh_execution_fee_rates_failure_requires_previous_rates() {
        let fee_response: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_fee_rate.json"),
        )
        .unwrap();
        let failing = Arc::new(AtomicBool::new(false));
        let response = fee_response.clone();
        let failure_flag = Arc::clone(&failing);

        let router = Router::new().route(
            "/v5/account/fee-rate",
            get(move || {
                let response = response.clone();
                let failing = Arc::clone(&failure_flag);
                async move {
                    if failing.load(Ordering::Relaxed) {
                        Json(serde_json::json!({
                            "retCode": 10001,
                            "retMsg": "fee rate request failed",
                            "result": {},
                            "retExtInfo": {},
                            "time": 1_697_673_900_000_i64
                        }))
                    } else {
                        Json(response)
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, _cache) = test_execution_client();
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        client.http_client.cache_instrument(instrument);
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let refresh = || client.refresh_execution_fee_rates(&[BybitProductType::Linear]);

        failing.store(true, Ordering::Relaxed);
        let error = refresh().await.unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("failed to request Linear execution fee rates: "),
            "{error}"
        );
        assert!(client.dispatch_state.fee_rates.is_empty());

        failing.store(false, Ordering::Relaxed);
        refresh().await.unwrap();
        let previous = *client.dispatch_state.fee_rates.get(&instrument_id).unwrap();

        failing.store(true, Ordering::Relaxed);
        refresh().await.unwrap();
        assert_eq!(
            *client.dispatch_state.fee_rates.get(&instrument_id).unwrap(),
            previous
        );
        server.abort();
    }

    #[rstest]
    fn test_rest_recovery_cleans_after_core_applies_terminal_report() {
        let (mut client, cache) = test_execution_client();
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument.clone());
        client.http_client.instruments_cache.store(instruments);
        let client_order_id = ClientOrderId::from("O-REST-ONLY");
        let venue_order_id = VenueOrderId::from("BYBIT-ORDER-001");
        let account_id = client.core.account_id;
        client.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("S-001"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                venue_position_id: None,
            },
        );

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.5"))
            .price(Price::from("3000.00"))
            .build();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let mut terminal =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Filled, None);
        terminal.filled_qty = Quantity::from("0.5");

        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &terminal,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        assert!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );

        let order = cache.borrow().order(&client_order_id).unwrap().clone();
        let filled = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("rest-fill-1")),
            None,
            Some(Price::from("3000.00")),
            Some(Quantity::from("0.5")),
            None,
            None,
            None,
            Some(account_id),
        );
        cache.borrow_mut().update_order(&filled).unwrap();
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &terminal,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        assert!(client.dispatch_state.order_identities.is_empty());
        assert!(client.dispatch_state.order_venue_ids.is_empty());
        assert!(client.dispatch_state.venue_order_ids.is_empty());
        assert!(client.dispatch_state.terminal_order_quantities.is_empty());
    }

    #[rstest]
    fn test_cache_reconciliation_external_order_drains_pending_fill() {
        let (mut client, _cache) = test_execution_client();
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        let mut instruments = AHashMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        client.http_client.instruments_cache.store(instruments);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut report = sample_order_status_report(
            ClientOrderId::from("unused"),
            instrument_id,
            OrderStatus::Accepted,
            None,
        );
        report.client_order_id = None;
        cache_fee_rates(&client, instrument_id);
        let json = crate::common::testing::load_test_json("ws_account_execution_fast.json");
        let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
            serde_json::from_str(&json).unwrap();
        fast.data[0].category = BybitProductType::Linear;
        fast.data[0].symbol = Ustr::from("ETHUSDT");
        fast.data[0].order_id = report.venue_order_id.as_str().into();
        fast.data[0].order_link_id = Ustr::from("");
        fast.data[0].exec_price = "3000.00".to_string();
        fast.data[0].exec_qty = "0.5".to_string();
        dispatch_ws_message(
            &crate::websocket::messages::BybitWsMessage::AccountExecutionFast(fast),
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
        assert!(rx.try_recv().is_err());

        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &report,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                assert_eq!(fill.client_order_id, None);
                assert_eq!(fill.last_qty, Quantity::from("0.5"));
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert!(rx.try_recv().is_err());
        assert!(client.dispatch_state.order_identities.is_empty());
        assert!(client.dispatch_state.order_venue_ids.is_empty());
        assert!(client.dispatch_state.venue_order_ids.is_empty());
    }

    #[rstest]
    fn test_cache_reconciliation_order_identity_keeps_one_way_local_report() {
        let (client, cache) = test_execution_client();
        let client_order_id = ClientOrderId::from("O-ONEWAY-RECON");
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("10000.00"))
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let report =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Accepted, None);
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &report,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );

        let identity = client
            .dispatch_state
            .order_identities
            .get(&client_order_id)
            .unwrap();
        assert_eq!(identity.instrument_id, instrument_id);
        assert_eq!(identity.venue_position_id, None);
    }

    #[rstest]
    fn test_reconciled_order_update_emits_accepted_only_when_cache_lacks_it(
        #[values(false, true)] fast: bool,
        #[values(false, true)] accepted: bool,
        #[values("cancel", "amend", "fill")] update: &str,
    ) {
        let (mut client, cache, mut order, report) = restored_order_client(fast);
        let event = if accepted {
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id)
        } else {
            TestOrderEventStubs::submitted(&order, client.core.account_id)
        };

        order.apply(event).unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        reconcile_report(&client, &report);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let message = match (update, fast) {
            ("cancel", _) => {
                restored_order_message(BybitOrderStatus::Canceled, "30000", "1700000005000")
            }
            ("amend", _) => restored_order_message(BybitOrderStatus::New, "31000", "1700000005000"),
            (_, false) => {
                let json = load_test_json("ws_account_execution.json");
                let mut msg: BybitWsAccountExecutionMsg = serde_json::from_str(&json).unwrap();
                msg.data[0].order_id = Ustr::from(report.venue_order_id.as_str());
                msg.data[0].order_link_id = Ustr::from(order.client_order_id().as_str());
                msg.data[0].side = BybitOrderSide::Buy;
                msg.data[0].exec_qty = "0.010".to_string();
                msg.data[0].exec_price = "30000.0".to_string();
                BybitWsMessage::AccountExecution(msg)
            }
            (_, true) => {
                let json = load_test_json("ws_account_execution_fast.json");
                let mut msg: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
                    serde_json::from_str(&json).unwrap();
                msg.data[0].symbol = Ustr::from("BTCUSDT");
                msg.data[0].order_id = Ustr::from(report.venue_order_id.as_str());
                msg.data[0].order_link_id = Ustr::from(order.client_order_id().as_str());
                msg.data[0].side = BybitOrderSide::Buy;
                msg.data[0].exec_qty = "0.010".to_string();
                msg.data[0].exec_price = "30000.0".to_string();
                BybitWsMessage::AccountExecutionFast(msg)
            }
        };

        dispatch_restored(&client, &message);
        let events = apply_dispatched_events(&mut rx, &mut order);

        let expected = match (update, fast, accepted) {
            ("cancel", _, true) => vec!["canceled"],
            ("cancel", _, false) => vec!["accepted", "canceled"],
            ("amend", _, true) => vec!["updated"],
            ("amend", _, false) => vec!["accepted"],
            (_, false, true) => vec!["filled"],
            (_, false, false) => vec!["accepted", "filled"],
            (_, true, true) => vec!["fill_report"],
            (_, true, false) => vec!["accepted", "fill_report"],
        };

        let expected_price = if update == "amend" && accepted {
            Price::from("31000.0")
        } else {
            Price::from("30000.0")
        };

        assert_eq!(events, expected);
        assert_eq!(order.price(), Some(expected_price));
    }

    #[rstest]
    fn test_restored_order_snapshot_follows_report_venue_state() {
        let (mut client, cache, mut order, mut report) = restored_order_client(false);
        let accepted =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id);
        order.apply(accepted).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        report.price = Some(Price::from("31000.0"));
        report.ts_last = UnixNanos::from(1_700_000_004_000_000_000);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        reconcile_report(&client, &report);
        let stale = restored_order_message(BybitOrderStatus::New, "29000", "1700000003000");
        dispatch_restored(&client, &stale);
        let amended = restored_order_message(BybitOrderStatus::New, "30000", "1700000005000");
        dispatch_restored(&client, &amended);
        reconcile_report(&client, &report);
        let amended = restored_order_message(BybitOrderStatus::New, "31000", "1700000006000");
        dispatch_restored(&client, &amended);

        let mut prices = Vec::new();

        while let Ok(event) = rx.try_recv() {
            let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event else {
                panic!("expected OrderUpdated, found {event:?}");
            };

            prices.push(updated.price);
        }

        assert_eq!(
            prices,
            vec![Some(Price::from("30000.0")), Some(Price::from("31000.0"))]
        );
    }

    fn cache_spot_instrument(client: &BybitExecutionClient) -> InstrumentId {
        let spot: BybitInstrumentSpotResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_spot.json")).unwrap();
        let ts = UnixNanos::default();
        let instrument = parse_spot_instrument(&spot.result.list[0], ts, ts).unwrap();
        let instrument_id = instrument.id();
        client.http_client.cache_instrument(instrument);
        instrument_id
    }

    #[rstest]
    #[case::waiting(BybitOrderStatus::Deactivated, "0")]
    #[case::active(BybitOrderStatus::Canceled, "0")]
    #[case::partial_cancel(BybitOrderStatus::PartiallyFilledCanceled, "0.004")]
    #[case::partial_reject(BybitOrderStatus::Rejected, "0.004")]
    fn test_spot_cancel_confirmations_across_http_and_websocket(
        #[case] status: BybitOrderStatus,
        #[case] filled: &str,
        #[values(false, true)] fast: bool,
        #[values(false, true)] http_first: bool,
    ) {
        let (mut client, _) = test_execution_client();
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let state = &client.dispatch_state;
        let instrument_id = cache_spot_instrument(&client);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut message =
            restored_order_message(BybitOrderStatus::Canceled, "30000", "1700000005000");

        let BybitWsMessage::AccountOrder(msg) = &mut message else {
            unreachable!()
        };

        let limit = &mut msg.data[0];
        limit.category = BybitProductType::Spot;
        limit.cum_exec_qty = filled.to_string();
        let mut stop = limit.clone();
        stop.order_link_id = Ustr::from("client-2");
        stop.order_id = Ustr::from("stop-id");
        stop.order_status = status;
        stop.trigger_price = "31000".to_string();
        msg.data.push(stop);

        let orders = msg
            .data
            .iter()
            .zip([OrderType::Limit, OrderType::StopLimit])
            .map(|(order, order_type)| {
                let cid = ClientOrderId::new(order.order_link_id);

                let owner = StrategyId::from(if order_type == OrderType::Limit {
                    "S-001"
                } else {
                    "S-002"
                });

                state.order_identities.insert(
                    cid,
                    OrderIdentity {
                        instrument_id,
                        strategy_id: owner,
                        order_side: OrderSide::Buy,
                        order_type,
                        venue_position_id: None,
                    },
                );

                state.insert_accepted(cid);
                let mut report =
                    sample_order_status_report(cid, instrument_id, OrderStatus::Canceled, None);
                report.order_type = order_type;
                report.venue_order_id = VenueOrderId::new(order.order_id);
                report.quantity = Quantity::from(order.qty.as_str());
                report.filled_qty = Quantity::from(order.cum_exec_qty.as_str());
                (cid, owner, report)
            })
            .collect::<Vec<_>>();

        let confirm = || {
            for (cid, owner, report) in &orders {
                emit_cancel_confirmation(
                    &client.http_client,
                    state,
                    &client.emitter,
                    *owner,
                    *cid,
                    report,
                    status,
                    false,
                );
            }
        };

        if http_first {
            confirm();
            dispatch_restored(&client, &message);
        } else {
            dispatch_restored(&client, &message);
            confirm();
        }

        for (cid, owner, report) in orders {
            if report.order_type == OrderType::StopLimit && status != BybitOrderStatus::Deactivated
            {
                let ExecutionEvent::Order(OrderEventAny::Triggered(triggered)) =
                    rx.try_recv().unwrap()
                else {
                    panic!("expected trigger before cancellation");
                };

                assert_eq!(triggered.client_order_id, cid);
                assert_eq!(triggered.venue_order_id, Some(report.venue_order_id));
                assert_eq!(triggered.strategy_id, owner);
                assert_eq!(triggered.instrument_id, instrument_id);
                assert_eq!(triggered.account_id, Some(client.core.account_id));
            }

            let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = rx.try_recv().unwrap()
            else {
                panic!("expected cancellation");
            };

            assert_eq!(canceled.client_order_id, cid);
            assert_eq!(canceled.venue_order_id, Some(report.venue_order_id));
            assert_eq!(canceled.strategy_id, owner);
            assert_eq!(canceled.instrument_id, instrument_id);
            assert_eq!(canceled.account_id, Some(client.core.account_id));
            let pending = fast && report.filled_qty.is_positive();
            assert_eq!(state.order_was_terminal(cid), !pending);
            assert_eq!(state.order_identities.contains_key(&cid), pending);
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_spot_cancel_confirmation_drains_queued_fast_fill() {
        let (mut client, _) = test_execution_client();
        client.dispatch_state = Arc::new(WsDispatchState::new(true));
        let state = &client.dispatch_state;
        let instrument_id = cache_spot_instrument(&client);
        cache_fee_rates(&client, instrument_id);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let cid = ClientOrderId::from("spot-stop");
        let owner = StrategyId::from("OWNER-001");
        let mut report =
            sample_order_status_report(cid, instrument_id, OrderStatus::Canceled, None);
        report.order_type = OrderType::StopLimit;
        report.filled_qty = Quantity::from("0.004");
        state.order_identities.insert(
            cid,
            OrderIdentity {
                instrument_id,
                strategy_id: owner,
                order_side: OrderSide::Sell,
                order_type: report.order_type,
                venue_position_id: None,
            },
        );

        let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
            serde_json::from_str(&load_test_json("ws_account_execution_fast.json")).unwrap();
        let fill = &mut fast.data[0];
        fill.category = BybitProductType::Spot;
        fill.symbol = Ustr::from("BTCUSDT");
        fill.order_link_id = Ustr::from("");
        fill.order_id = report.venue_order_id.as_str().into();
        fill.exec_price = "30000.00".to_string();
        fill.exec_qty = "0.004".to_string();
        let trade_id = TradeId::new(fill.exec_id.as_str());
        let message = BybitWsMessage::AccountExecutionFast(fast);
        dispatch_restored(&client, &message);
        assert!(rx.try_recv().is_err());

        emit_cancel_confirmation(
            &client.http_client,
            state,
            &client.emitter,
            owner,
            cid,
            &report,
            BybitOrderStatus::PartiallyFilledCanceled,
            false,
        );
        dispatch_restored(&client, &message);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Triggered(_))
        ));

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.try_recv().unwrap() else {
            panic!("expected queued execution before cancellation");
        };

        assert_eq!(fill.client_order_id, Some(cid));
        assert_eq!(fill.venue_order_id, report.venue_order_id);
        assert_eq!(fill.trade_id, trade_id);
        assert_eq!(fill.last_qty, report.filled_qty);
        assert_eq!(fill.last_px, Price::from("30000.00"));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));
        assert!(rx.try_recv().is_err());
        assert!(state.order_was_terminal(cid));
    }

    fn restored_spot_stop_client(
        fast: bool,
        submitted: bool,
        status: OrderStatus,
    ) -> (BybitExecutionClient, Rc<RefCell<Cache>>, OrderStatusReport) {
        let (mut client, cache) = test_execution_client();
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        set_exec_event_sender(tx);
        client.start().unwrap();
        let instrument_id = cache_spot_instrument(&client);
        let instruments = client.http_client.instruments_cache.load();
        let instrument = instruments.get(&instrument_id.symbol.inner()).unwrap();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let cid = ClientOrderId::from("client-1");
        let mut order = OrderTestBuilder::new(OrderType::LimitIfTouched)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("30000.0"))
            .trigger_price(Price::from("29000.0"))
            .build();

        if submitted {
            order
                .apply(TestOrderEventStubs::submitted(
                    &order,
                    client.core.account_id,
                ))
                .unwrap();
        }

        let mut report = sample_order_status_report(cid, instrument_id, status, None);
        report.order_type = order.order_type();
        report.venue_order_id = VenueOrderId::from("abcdef123456");
        report.quantity = order.quantity();
        report.price = order.price();
        report.trigger_price = order.trigger_price();

        if status == OrderStatus::PartiallyFilled {
            report.filled_qty = Quantity::from("0.004");
            report.avg_px = Some(dec!(30000));
        }

        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        (client, cache, report)
    }

    #[rstest]
    #[tokio::test]
    async fn test_restored_spot_stop_observes_only_own_account_while_started(
        #[values(false, true)] disconnect: bool,
    ) {
        let (mut client, _, report) = restored_spot_stop_client(false, true, OrderStatus::Accepted);
        let cid = report.client_order_id.unwrap();
        reconcile_report(&client, &report);
        let order = client.core.get_order(&cid).unwrap();
        let topic = get_event_order_topic(order.strategy_id());

        let OrderEventAny::Accepted(mut event) =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id)
        else {
            unreachable!()
        };

        event.reconciliation = true;
        event.account_id = AccountId::from("BYBIT-002");
        msgbus::publish_order_event(topic, &OrderEventAny::Accepted(event));
        assert!(!client.dispatch_state.emitted_accepted.contains(&cid));

        client.start().unwrap();

        if disconnect {
            client.disconnect().await.unwrap();
        } else {
            client.stop().unwrap();
        }

        event.account_id = client.core.account_id;
        msgbus::publish_order_event(topic, &OrderEventAny::Accepted(event));
        assert!(!client.dispatch_state.emitted_accepted.contains(&cid));

        client.start().unwrap();
        msgbus::publish_order_event(topic, &OrderEventAny::Accepted(event));
        assert!(client.dispatch_state.emitted_accepted.contains(&cid));
    }

    #[rstest]
    fn test_restored_spot_stop_amendment(
        #[values(false, true)] fast: bool,
        #[values(false, true)] applied: bool,
        #[values(false, true)] changed: bool,
    ) {
        let (mut client, cache, mut report) =
            restored_spot_stop_client(fast, true, OrderStatus::Triggered);
        let cid = report.client_order_id.unwrap();

        if changed {
            report.quantity = Quantity::from("0.020");
        }

        report.ts_last = UnixNanos::from(1_700_000_004_000_000_000);
        reconcile_report(&client, &report);

        if applied {
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            let mut engine = ExecutionEngine::new(clock, cache, None);
            engine.reconcile_order_with_fills(&report, &[]);
        }

        let mut order = client.core.get_order(&cid).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        for (quantity, updated) in [
            ("0.010", "1700000002000"),
            ("0.015", "1700000003000"),
            (if changed { "0.020" } else { "0.010" }, "1700000004000"),
            ("0.030", "1700000005000"),
        ] {
            let mut message = restored_order_message(BybitOrderStatus::New, "30000", updated);

            let BybitWsMessage::AccountOrder(msg) = &mut message else {
                unreachable!()
            };

            msg.data[0].category = BybitProductType::Spot;
            msg.data[0].trigger_price = "29000".to_string();
            msg.data[0].qty = quantity.to_string();
            dispatch_restored(&client, &message);
        }

        let expected = if applied {
            vec!["updated"]
        } else {
            vec!["accepted", "triggered", "updated", "updated", "updated"]
        };

        assert_eq!(apply_dispatched_events(&mut rx, &mut order), expected);
        assert_eq!(order.quantity(), Quantity::from("0.030"));
        assert_eq!(order.is_triggered(), Some(true));
    }

    #[rstest]
    #[case::waiting(OrderStatus::Accepted, BybitOrderStatus::Deactivated)]
    #[case::triggered(OrderStatus::Triggered, BybitOrderStatus::Canceled)]
    #[case::partial(
        OrderStatus::PartiallyFilled,
        BybitOrderStatus::PartiallyFilledCanceled
    )]
    fn test_restored_spot_stop_after_startup_reconciliation(
        #[case] status: OrderStatus,
        #[case] terminal: BybitOrderStatus,
        #[values(false, true)] submitted: bool,
        #[values(false, true)] fast: bool,
    ) {
        let (mut client, cache, report) = restored_spot_stop_client(fast, submitted, status);
        let cid = report.client_order_id.unwrap();
        reconcile_report(&client, &report);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, cache, None);
        engine.reconcile_order_with_fills(&report, &[]);
        let mut order = client.core.get_order(&cid).unwrap();
        assert_eq!(order.status(), status);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut cancel = restored_order_message(terminal, "30000", "1700000005000");

        let BybitWsMessage::AccountOrder(msg) = &mut cancel else {
            unreachable!()
        };

        msg.data[0].category = BybitProductType::Spot;
        msg.data[0].trigger_price = "29000".to_string();
        msg.data[0].cum_exec_qty = report.filled_qty.to_string();
        dispatch_restored(&client, &cancel);

        assert_eq!(
            apply_dispatched_events(&mut rx, &mut order),
            vec!["canceled"]
        );
        assert_eq!(order.filled_qty(), report.filled_qty);
    }

    #[rstest]
    #[case::waiting_cancel(
        false,
        OrderStatus::Accepted,
        BybitOrderStatus::Deactivated,
        "canceled"
    )]
    #[case::waiting_reject(false, OrderStatus::Accepted, BybitOrderStatus::Rejected, "rejected")]
    #[case::triggered_cancel(true, OrderStatus::Triggered, BybitOrderStatus::Canceled, "canceled")]
    #[case::triggered_reject(true, OrderStatus::Triggered, BybitOrderStatus::Rejected, "rejected")]
    #[case::offline_trigger(false, OrderStatus::Triggered, BybitOrderStatus::Canceled, "canceled")]
    #[case::offline_partial(
        false,
        OrderStatus::PartiallyFilled,
        BybitOrderStatus::PartiallyFilledCanceled,
        "canceled"
    )]
    fn test_restored_spot_stop_preserves_trigger_state(
        #[case] cached_trigger: bool,
        #[case] status: OrderStatus,
        #[case] terminal: BybitOrderStatus,
        #[case] expected: &str,
        #[values(false, true)] fast: bool,
    ) {
        let (mut client, cache) = test_execution_client();
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let ts = UnixNanos::default();
        let instrument_id = cache_spot_instrument(&client);
        let cid = ClientOrderId::from("client-1");
        let vid = VenueOrderId::from("abcdef123456");
        let mut order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("30000.0"))
            .trigger_price(Price::from("31000.0"))
            .build();
        let account_id = client.core.account_id;
        order
            .apply(TestOrderEventStubs::accepted(&order, account_id, vid))
            .unwrap();

        if cached_trigger {
            order
                .apply(OrderEventAny::Triggered(OrderTriggered::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument_id,
                    cid,
                    UUID4::new(),
                    ts,
                    ts,
                    false,
                    Some(vid),
                    Some(account_id),
                    None,
                )))
                .unwrap();
        }

        let mut report = sample_order_status_report(cid, instrument_id, status, None);
        report.order_type = order.order_type();
        report.venue_order_id = vid;
        report.quantity = order.quantity();
        report.price = order.price();
        report.trigger_price = order.trigger_price();

        if status == OrderStatus::PartiallyFilled {
            report.filled_qty = Quantity::from("0.004");
            report.avg_px = Some(dec!(30000));
        }

        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        reconcile_report(&client, &report);

        let instruments = client.http_client.instruments_cache.load();
        let instrument = instruments.get(&instrument_id.symbol.inner()).unwrap();
        if let Some(event) = reconcile_order_report(&order, &report, Some(instrument), ts) {
            order = cache.borrow_mut().update_order(&event).unwrap();
        }

        assert_eq!(order.status(), status);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut replay =
            restored_order_message(BybitOrderStatus::Untriggered, "30000", "1700000005000");

        let BybitWsMessage::AccountOrder(msg) = &mut replay else {
            unreachable!()
        };

        msg.data[0].category = BybitProductType::Spot;
        msg.data[0].trigger_price = "31000".to_string();

        if status == OrderStatus::Triggered {
            msg.data[0].order_status = BybitOrderStatus::New;
        } else if status == OrderStatus::PartiallyFilled {
            msg.data[0].order_status = BybitOrderStatus::PartiallyFilled;
            msg.data[0].cum_exec_qty = "0.004".to_string();
        }

        dispatch_restored(&client, &replay);

        let BybitWsMessage::AccountOrder(msg) = &mut replay else {
            unreachable!()
        };

        msg.data[0].order_status = terminal;
        dispatch_restored(&client, &replay);

        if expected == "canceled" {
            report.order_status = OrderStatus::Canceled;
            emit_cancel_confirmation(
                &client.http_client,
                &client.dispatch_state,
                &client.emitter,
                order.strategy_id(),
                cid,
                &report,
                terminal,
                false,
            );
        }

        assert_eq!(apply_dispatched_events(&mut rx, &mut order), vec![expected]);
        assert_eq!(order.is_triggered(), Some(status == OrderStatus::Triggered));
        assert_eq!(order.filled_qty(), report.filled_qty);

        if fast && status == OrderStatus::PartiallyFilled {
            assert!(client.dispatch_state.order_identities.contains_key(&cid));
            cache.borrow_mut().update_order(order.last_event()).unwrap();
            reconcile_report(&client, &report);
        }

        assert!(client.dispatch_state.order_was_terminal(cid));
    }

    #[rstest]
    fn test_reconciliation_restores_acceptance_after_cache_accepts_order(
        #[values(false, true)] fast: bool,
    ) {
        let (mut client, cache, mut order, report) = restored_order_client(fast);
        let submitted = TestOrderEventStubs::submitted(&order, client.core.account_id);
        order.apply(submitted).unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        reconcile_report(&client, &report);
        let accepted =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id);
        order.apply(accepted.clone()).unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();
        reconcile_report(&client, &report);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let canceled = restored_order_message(BybitOrderStatus::Canceled, "30000", "1700000005000");
        dispatch_restored(&client, &canceled);

        assert_eq!(
            apply_dispatched_events(&mut rx, &mut order),
            vec!["canceled"]
        );
    }

    #[rstest]
    fn test_stale_open_report_after_terminal_dispatch_keeps_order_untracked(
        #[values(false, true)] fast: bool,
    ) {
        let (mut client, cache, mut order, report) = restored_order_client(fast);
        let cid = order.client_order_id();
        let accepted =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id);
        order.apply(accepted).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        reconcile_report(&client, &report);

        let canceled = restored_order_message(BybitOrderStatus::Canceled, "30000", "1700000005000");
        dispatch_restored(&client, &canceled);
        let terminal = rx.try_recv().unwrap();

        // Reconciliation can finish before the engine applies the cancellation
        reconcile_report(&client, &report);
        let late = restored_order_message(BybitOrderStatus::New, "31000", "1700000004000");
        dispatch_restored(&client, &late);

        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = terminal else {
            panic!("expected a cancellation for the tracked order, found {terminal:?}");
        };

        assert_eq!(canceled.client_order_id, cid);
        assert_eq!(canceled.venue_order_id, Some(report.venue_order_id));
        let state = &client.dispatch_state;
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.order_venue_ids.contains_key(&cid));
        assert!(!state.venue_order_ids.contains_key(&report.venue_order_id));
        assert!(!state.emitted_accepted.contains(&cid));
        assert!(!state.order_snapshots.contains_key(&cid));
        let replay = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::Order(replayed)) = replay else {
            panic!("expected an untracked status report, found {replay:?}");
        };

        assert_eq!(replayed.client_order_id, Some(cid));
        assert_eq!(replayed.venue_order_id, report.venue_order_id);
        assert_eq!(replayed.order_status, OrderStatus::Accepted);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_acceptance_repair_seeds_snapshot_before_publishing_marker(
        #[values(false, true)] fast: bool,
    ) {
        let (mut client, cache, mut order, mut report) = restored_order_client(fast);
        let cid = order.client_order_id();
        let submitted = TestOrderEventStubs::submitted(&order, client.core.account_id);
        order.apply(submitted).unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        report.ts_last = UnixNanos::from(1_700_000_003_000_000_000);
        reconcile_report(&client, &report);
        cache.borrow_mut().update_order(&accepted).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let state = client.dispatch_state.as_ref();
        assert!(!state.order_snapshots.contains_key(&cid));
        assert!(state.emitted_accepted.insert(cid));

        thread::scope(|scope| {
            let (locked_tx, locked_rx) = mpsc::channel();
            let (seeded_tx, seeded_rx) = mpsc::channel();

            scope.spawn(move || {
                // Hold the acceptance shard until the snapshot is visible
                state.emitted_accepted.retain(|id| {
                    if *id != cid {
                        return true;
                    }

                    locked_tx.send(()).unwrap();
                    let _ = seeded_rx.recv();
                    false
                });
            });

            locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            scope.spawn(move || {
                wait_until(
                    || state.order_snapshots.contains_key(&cid),
                    Duration::from_secs(5),
                );
                seeded_tx.send(()).unwrap();
            });

            reconcile_report(&client, &report);
        });

        let amended = restored_order_message(BybitOrderStatus::New, "32000", "1700000005000");
        dispatch_restored(&client, &amended);
        let stale = restored_order_message(BybitOrderStatus::New, "31000", "1700000004000");
        dispatch_restored(&client, &stale);

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event else {
            panic!("expected one amendment after acceptance repair, found {event:?}");
        };

        assert_eq!(updated.client_order_id, cid);
        assert_eq!(updated.venue_order_id, Some(report.venue_order_id));
        assert_eq!(updated.quantity, report.quantity);
        assert_eq!(updated.price, Some(Price::from("32000.0")));
        assert_eq!(updated.trigger_price, None);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_reconciliation_and_terminal_dispatch_serialize_order_state(
        #[values(false, true)] fast: bool,
    ) {
        let (mut client, cache, mut order, report) = restored_order_client(fast);
        let cid = order.client_order_id();
        let accepted =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id);
        order.apply(accepted).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        reconcile_report(&client, &report);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let state = client.dispatch_state.as_ref();
        let account_id = client.core.account_id;
        let clock = client.clock;
        let instruments = Arc::clone(&client.http_client.instruments_cache);
        let emitter = client.emitter.clone();
        let lifecycle = parking_lot::MutexGuard::mutex(&state.lock_order_lifecycle());
        let deadline = Duration::from_secs(5);
        state.order_snapshots.remove(&cid);

        thread::scope(|scope| {
            let (locked_tx, locked_rx) = mpsc::channel();
            let (publish_tx, publish_rx) = mpsc::channel();
            let (restored_tx, restored_rx) = mpsc::channel();
            let (dispatch_tx, dispatch_rx) = mpsc::channel();

            scope.spawn(move || {
                // Pause restore after the snapshot write and before identity publication
                state.emitted_accepted.retain(|id| {
                    if *id != cid {
                        return true;
                    }

                    locked_tx.send(()).unwrap();
                    let _ = publish_rx.recv();
                    true
                });
            });

            locked_rx.recv_timeout(deadline).unwrap();

            scope.spawn(move || {
                wait_until(|| state.order_snapshots.contains_key(&cid), deadline);
                assert!(
                    lifecycle.try_lock().is_none(),
                    "restore must hold the lifecycle lock"
                );

                // Pause terminal cleanup after removing the identity and before removing the snapshot
                let snapshot = state.order_snapshots.entry(cid);

                scope.spawn(move || {
                    let canceled = restored_order_message(
                        BybitOrderStatus::Canceled,
                        "30000",
                        "1700000005000",
                    );
                    dispatch_tx.send(()).unwrap();
                    dispatch_ws_message(
                        &canceled,
                        account_id,
                        &instruments.load(),
                        clock,
                        state,
                        &emitter,
                    );
                });

                dispatch_rx.recv_timeout(deadline).unwrap();
                publish_tx.send(()).unwrap();
                restored_rx.recv_timeout(deadline).unwrap();
                wait_until(|| !state.order_identities.contains_key(&cid), deadline);
                assert!(
                    lifecycle.try_lock().is_none(),
                    "dispatch must hold the lifecycle lock"
                );
                drop(snapshot);
            });

            reconcile_report(&client, &report);
            restored_tx.send(()).unwrap();
        });

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event else {
            panic!("expected a tracked cancellation, found {event:?}");
        };

        assert_eq!(canceled.client_order_id, cid);
        assert_eq!(canceled.venue_order_id, Some(report.venue_order_id));
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.order_venue_ids.contains_key(&cid));
        assert!(!state.venue_order_ids.contains_key(&report.venue_order_id));
        assert!(!state.order_snapshots.contains_key(&cid));
        assert!(!state.emitted_accepted.contains(&cid));
        assert!(rx.try_recv().is_err());
    }

    fn restored_order_client(
        fast: bool,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        OrderAny,
        OrderStatusReport,
    ) {
        let (mut client, cache) = test_execution_client();
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = fast;
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[0],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        client
            .http_client
            .instruments_cache
            .store(AHashMap::from_iter([(
                instrument_id.symbol.inner(),
                instrument,
            )]));
        cache_fee_rates(&client, instrument_id);
        let client_order_id = ClientOrderId::from("client-1");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(client.core.trader_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("30000.0"))
            .build();
        let mut report =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Accepted, None);
        report.venue_order_id = VenueOrderId::from("abcdef123456");
        report.quantity = Quantity::from("0.010");
        report.price = Some(Price::from("30000.0"));
        (client, cache, order, report)
    }

    fn restored_order_harness(
        fast: bool,
        accepted: bool,
    ) -> (
        BybitExecutionClient,
        ExecutionHarness,
        OrderStatusReport,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let (mut client, _, mut order, report) = restored_order_client(fast);
        let account_id = client.core.account_id;
        let instrument = client.http_client.instruments_cache.load()
            [&order.instrument_id().symbol.inner()]
            .clone();

        let harness = ExecutionHarness::new(
            client.core.trader_id,
            *BYBIT_CLIENT_ID,
            account_id,
            instrument,
        );

        client.core = ExecutionClientCore::new(
            client.core.trader_id,
            *BYBIT_CLIENT_ID,
            *BYBIT_VENUE,
            OmsType::Netting,
            account_id,
            AccountType::Margin,
            None,
            harness.cache().clone(),
        );

        register_startup_account(harness.cache(), account_id);
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if accepted {
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    report.venue_order_id,
                ))
                .unwrap();
        }

        harness
            .cache()
            .borrow_mut()
            .add_order(
                order.clone(),
                None,
                accepted.then_some(*BYBIT_CLIENT_ID),
                false,
            )
            .unwrap();
        client.start().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        if accepted {
            reconcile_report(&client, &report);
        }

        client
            .dispatch_state
            .seed_restored_order_snapshot(&order, report.ts_last);

        (client, harness, report, rx)
    }

    fn restored_amend_command(
        harness: &ExecutionHarness,
        order: &OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
    ) -> ModifyOrder {
        restored_amend_command_as(harness, order, order.strategy_id(), quantity, price)
    }

    fn restored_amend_command_as(
        harness: &ExecutionHarness,
        order: &OrderAny,
        strategy_id: StrategyId,
        quantity: Option<Quantity>,
        price: Option<Price>,
    ) -> ModifyOrder {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let endpoint = MessagingSwitchboard::risk_engine_queue_execute();
        msgbus::register_trading_command_endpoint(
            endpoint,
            TypedIntoHandler::from(move |cmd| {
                tx.send(cmd).unwrap();
            }),
        );

        let mut strategy = harness.register_exec_tester(strategy_id, order.quantity());
        strategy
            .modify_order(
                order.client_order_id(),
                quantity,
                price,
                None,
                Some(harness.client_id()),
                None,
            )
            .unwrap();

        let TradingCommand::ModifyOrder(command) = rx.try_recv().unwrap() else {
            panic!("expected a strategy amendment command");
        };

        assert_eq!(
            harness
                .cache()
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .pending_command_ids(Some(OrderStatus::PendingUpdate))
                .last(),
            Some(&command.command_id),
        );
        command
    }

    fn register_restored_amend(
        client: &BybitExecutionClient,
        amend: &ModifyOrder,
        request_id: &str,
    ) {
        client.dispatch_state.pending_amend_requests.lock().insert(
            request_id,
            PendingAmendRequest {
                orders: vec![client.pending_amend_order(amend)],
                batch: false,
                option_price_claimed: false,
            },
        );
    }

    fn amend_refusal(request_id: &str, venue_order_id: Option<VenueOrderId>) -> BybitWsMessage {
        let mut response: Value =
            serde_json::from_str(&load_test_json("ws_order_response.json")).unwrap();
        response["op"] = json!("order.amend");
        response["reqId"] = json!(request_id);
        response["retCode"] = json!(110_001);
        response["retMsg"] = json!("Order does not exist");
        response["data"] =
            venue_order_id.map_or_else(|| json!({}), |id| json!({"orderId": id.as_str()}));
        BybitWsMessage::OrderResponse(serde_json::from_value(response).unwrap())
    }

    fn restored_execution(
        report: &OrderStatusReport,
        trade_id: TradeId,
        leaves_qty: &str,
        fast: bool,
    ) -> BybitWsMessage {
        let file = if fast {
            "ws_account_execution_fast.json"
        } else {
            "ws_account_execution.json"
        };

        let mut execution: Value = serde_json::from_str(&load_test_json(file)).unwrap();
        let row = &mut execution["data"][0];
        row["symbol"] = json!("BTCUSDT");
        row["orderId"] = json!(report.venue_order_id.as_str());
        row["orderLinkId"] = json!(report.client_order_id.unwrap().as_str());
        row["side"] = json!("Buy");
        row["execId"] = json!(trade_id.as_str());
        row["execQty"] = json!("0.010");
        row["execPrice"] = json!("30000.0");

        if fast {
            BybitWsMessage::AccountExecutionFast(serde_json::from_value(execution).unwrap())
        } else {
            row["leavesQty"] = json!(leaves_qty);
            BybitWsMessage::AccountExecution(serde_json::from_value(execution).unwrap())
        }
    }

    #[rstest]
    #[case::single("order.amend", 110_001, None, false, false)]
    #[case::whole_batch("order.amend-batch", 10_404, None, false, false)]
    #[case::batch_item("order.amend-batch", 0, Some(110_001), false, false)]
    #[case::ambiguous_single("order.amend", 10_016, None, false, false)]
    #[case::ambiguous_batch("order.amend-batch", 10_016, None, false, false)]
    #[case::ambiguous_batch_item("order.amend-batch", 0, Some(10_016), false, false)]
    #[case::restored_after_registration("order.amend", 110_001, None, false, true)]
    #[case::fast("order.amend", 110_001, None, true, false)]
    #[tokio::test]
    async fn test_ws_amend_refusal_after_final_trade(
        #[case] operation: &str,
        #[case] code: i64,
        #[case] item_code: Option<i64>,
        #[case] fast: bool,
        #[case] restore_after_registration: bool,
    ) {
        let (route, mut socket) = StartupSocket::route(Some(AUTH_ACCEPTED));
        let router = Router::new().route("/v5/trade", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, harness, report, mut rx) = restored_order_harness(fast, true);
        client.ws_trade = BybitWebSocketClient::new_trade(
            BybitEnvironment::Testnet,
            client.http_client.clone(),
            Some(format!("ws://{addr}/v5/trade")),
            client.config.heartbeat_interval_secs,
            client.config.transport_backend,
            None,
        );
        let epoch = client.ws_trade.connect_with_epoch().await.unwrap();
        client
            .ws_trade
            .require_authenticated_on(&epoch)
            .await
            .unwrap();
        assert_eq!(socket.next_event().await, StartupSocketEvent::Login);
        assert!(!harness.exec_engine().borrow().config().allow_overfills);

        let client_order_id = report.client_order_id.unwrap();
        let order = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .clone();
        let mut amend =
            restored_amend_command(&harness, &order, Some(Quantity::from("0.020")), None);
        amend.venue_order_id = None;
        let command_id = amend.command_id;
        let is_batch = operation == "order.amend-batch";
        let per_item = item_code.is_some();

        if restore_after_registration {
            client
                .dispatch_state
                .order_identities
                .remove(&client_order_id);
        }

        let mut sibling = amend.clone();
        sibling.client_order_id = ClientOrderId::from("O-AMEND-SIBLING");
        sibling.venue_order_id = Some(VenueOrderId::from("V-AMEND-SIBLING"));
        sibling.strategy_id = StrategyId::from("AMEND-SIBLING-001");
        sibling.command_id = UUID4::new();

        if per_item {
            client.dispatch_state.order_identities.insert(
                sibling.client_order_id,
                OrderIdentity {
                    instrument_id: sibling.instrument_id,
                    strategy_id: sibling.strategy_id,
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    venue_position_id: None,
                },
            );
        }

        if is_batch {
            let mut modifies = Vec::new();
            modifies.extend(per_item.then_some(sibling.clone()));
            modifies.push(amend);
            client
                .batch_modify_orders(BatchModifyOrders::new(
                    order.trader_id(),
                    Some(*BYBIT_CLIENT_ID),
                    order.strategy_id(),
                    order.instrument_id(),
                    modifies,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        } else {
            client.modify_order(amend).unwrap();
        }

        let StartupSocketEvent::Amend(request) = socket.next_event().await else {
            panic!("expected the amendment request");
        };

        assert_eq!(request["op"], operation);
        let args = &request["args"][0];
        let order_arg = if is_batch {
            &args["request"][usize::from(per_item)]
        } else {
            args
        };

        assert_eq!(order_arg["orderLinkId"], client_order_id.as_str());
        assert!(order_arg.get("orderId").is_none());
        assert_eq!(order_arg["qty"], "0.020");

        if restore_after_registration {
            reconcile_report(&client, &report);
            assert!(
                client
                    .dispatch_state
                    .order_identities
                    .contains_key(&client_order_id)
            );
        }

        let mut filled = restored_order_message(BybitOrderStatus::Filled, "30000", "1700000006000");

        let BybitWsMessage::AccountOrder(msg) = &mut filled else {
            unreachable!()
        };

        msg.data[0].cum_exec_qty = "0.010".to_string();
        dispatch_restored(&client, &filled);
        assert!(rx.try_recv().is_err());

        let trade_id = TradeId::from("T-AMEND-FILL");
        dispatch_restored(&client, &restored_execution(&report, trade_id, "0", fast));
        let fill = rx.try_recv().unwrap();
        assert!(
            matches!(&fill, ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.trade_id == trade_id && event.last_qty == Quantity::from("0.010"))
                || matches!(&fill, ExecutionEvent::Report(ExecutionReport::Fill(report))
                    if fast && report.trade_id == trade_id && report.last_qty == Quantity::from("0.010"))
        );
        AsyncRunner::handle_exec_event(fill);
        assert!(rx.try_recv().is_err());
        assert!(
            harness
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .is_pending_update()
        );
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );

        let reason = if code == 10_404 {
            "category is not correct/supported"
        } else {
            "Order does not exist"
        };

        let mut response: Value =
            serde_json::from_str(&load_test_json("ws_order_response.json")).unwrap();
        response["op"] = json!(operation);
        response["reqId"] = request["reqId"].clone();
        response["retCode"] = json!(code);
        response["retMsg"] = json!(match code {
            0 => "OK",
            10_016 => "Internal server error",
            _ => reason,
        });
        response["data"] = json!({});

        if let Some(item_code) = item_code {
            response["data"] = json!({"list": [
                {"orderId": sibling.venue_order_id.unwrap().as_str(), "orderLinkId": sibling.client_order_id.as_str()},
                {"orderId": "", "orderLinkId": client_order_id.as_str()}
            ]});
            response["retExtInfo"] = json!({"list": [
                {"code": 0, "msg": "OK"},
                {"code": item_code, "msg": reason}
            ]});
        }

        let response = BybitWsMessage::OrderResponse(serde_json::from_value(response).unwrap());
        dispatch_restored(&client, &response);

        let expected_status = if item_code.unwrap_or(code) == 10_016 {
            OrderStatus::PendingUpdate
        } else {
            let outcome = rx.try_recv().unwrap();

            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = &outcome else {
                panic!("expected ModifyRejected, found {outcome:?}");
            };

            assert_eq!(event.trader_id, client.core.trader_id);
            assert_eq!(event.account_id, order.account_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(report.venue_order_id));
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.reason.as_str(), reason);
            assert!(!event.reconciliation);
            AsyncRunner::handle_exec_event(outcome);
            OrderStatus::Filled
        };

        dispatch_restored(&client, &response);
        assert!(rx.try_recv().is_err());
        let cache = harness.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), expected_status);
        assert_eq!(order.quantity(), Quantity::from("0.010"));
        assert_eq!(order.filled_qty(), Quantity::from("0.010"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.000"));
        assert_eq!(order.trade_ids(), vec![&trade_id]);
        let position = cache.position(&order.position_id().unwrap()).unwrap();
        assert_eq!(position.quantity, Quantity::from("0.010"));
        assert_eq!(position.side, PositionSide::Long);
        assert_eq!(position.avg_px_open, dec!(30000.0));
        assert_eq!(position.trade_ids, AHashSet::from_iter([trade_id]));

        client.stop().unwrap();
        server.abort();
    }

    #[rstest]
    #[case::standard(false)]
    #[case::fast(true)]
    fn test_ws_amend_ack_after_fill(#[case] fast: bool) {
        let (mut client, harness, report, mut rx) = restored_order_harness(fast, true);
        let client_order_id = report.client_order_id.unwrap();
        let order = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .clone();
        let amend = restored_amend_command(&harness, &order, Some(Quantity::from("0.020")), None);
        let request_id = "amend-ack-after-fill";
        register_restored_amend(&client, &amend, request_id);

        let trade_id = TradeId::from("T-BEFORE-AMEND-ACK");
        dispatch_restored(
            &client,
            &restored_execution(&report, trade_id, "0.010", fast),
        );
        AsyncRunner::handle_exec_event(rx.try_recv().unwrap());
        assert!(rx.try_recv().is_err());

        {
            let cache = harness.cache().borrow();
            let order = cache.order(&client_order_id).unwrap();
            assert_eq!(order.status(), OrderStatus::PendingUpdate);
            assert_eq!(order.trade_ids(), vec![&trade_id]);
            assert_eq!(order.filled_qty(), Quantity::from("0.010"));
        }

        let mut ack: Value =
            serde_json::from_str(&load_test_json("ws_order_response.json")).unwrap();
        ack["op"] = json!("order.amend");
        ack["reqId"] = json!(request_id);
        ack["data"] = json!({
            "orderId": report.venue_order_id.as_str(),
            "orderLinkId": client_order_id.as_str(),
        });
        let ack = BybitWsMessage::OrderResponse(serde_json::from_value(ack).unwrap());
        dispatch_restored(&client, &ack);
        assert!(rx.try_recv().is_err());

        let mut updated =
            restored_order_message(BybitOrderStatus::PartiallyFilled, "30010", "1700000006000");

        let BybitWsMessage::AccountOrder(msg) = &mut updated else {
            unreachable!()
        };

        msg.data[0].qty = "0.020".to_string();
        msg.data[0].cum_exec_qty = "0.010".to_string();
        dispatch_restored(&client, &updated);
        AsyncRunner::handle_exec_event(rx.try_recv().unwrap());
        dispatch_restored(&client, &ack);
        assert!(rx.try_recv().is_err());

        let cache = harness.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.quantity(), Quantity::from("0.020"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.010"));
        assert_eq!(order.price(), Some(Price::from("30010.0")));
        assert_eq!(order.trade_ids(), vec![&trade_id]);
        let position = cache.position(&order.position_id().unwrap()).unwrap();
        assert_eq!(position.quantity, Quantity::from("0.010"));
        assert_eq!(position.trade_ids, AHashSet::from_iter([trade_id]));
        client.stop().unwrap();
    }

    #[rstest]
    #[case::fill_still_queued(false)]
    #[case::second_amendment_after_fill(true)]
    fn test_ws_amend_registration_after_final_trade(#[case] applied_trade: bool) {
        let (mut client, harness, report, mut rx) = restored_order_harness(false, true);
        let client_order_id = report.client_order_id.unwrap();
        let order = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .clone();
        let first = restored_amend_command(&harness, &order, Some(Quantity::from("0.020")), None);
        let first_request = "amend-registered-first";
        let second_request = "amend-registered-second";

        if applied_trade {
            register_restored_amend(&client, &first, first_request);
        }

        let mut filled = restored_order_message(BybitOrderStatus::Filled, "30000", "1700000006000");

        let BybitWsMessage::AccountOrder(msg) = &mut filled else {
            unreachable!()
        };

        msg.data[0].cum_exec_qty = "0.010".to_string();
        dispatch_restored(&client, &filled);
        let trade_id = TradeId::from("T-BEFORE-AMEND-REGISTRATION");
        dispatch_restored(&client, &restored_execution(&report, trade_id, "0", false));
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        let fill = rx.try_recv().unwrap();
        assert!(
            matches!(&fill, ExecutionEvent::Order(OrderEventAny::Filled(event))
            if event.trade_id == trade_id)
        );

        let mut amendments = vec![(first_request, first.command_id)];

        if applied_trade {
            AsyncRunner::handle_exec_event(fill);
            let second =
                restored_amend_command(&harness, &order, Some(Quantity::from("0.030")), None);
            register_restored_amend(&client, &second, second_request);
            amendments.push((second_request, second.command_id));
        } else {
            register_restored_amend(&client, &first, first_request);
            AsyncRunner::handle_exec_event(fill);
        }

        for (request_id, command_id) in amendments {
            assert!(
                harness
                    .cache()
                    .borrow()
                    .order(&client_order_id)
                    .unwrap()
                    .is_pending_update()
            );
            let response = amend_refusal(request_id, None);
            dispatch_restored(&client, &response);

            let outcome = rx.try_recv().unwrap();

            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = &outcome else {
                panic!("expected a refusal for {request_id}, found {outcome:?}");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.venue_order_id, Some(report.venue_order_id));
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.reason.as_str(), "Order does not exist");
            AsyncRunner::handle_exec_event(outcome);
        }

        let cache = harness.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.trade_ids(), vec![&trade_id]);
        assert_eq!(
            cache
                .position(&order.position_id().unwrap())
                .unwrap()
                .quantity,
            Quantity::from("0.010")
        );
        assert!(rx.try_recv().is_err());
        client.stop().unwrap();
    }

    #[rstest]
    fn test_ws_fast_amend_refusal_after_applied_fill_and_rest_snapshot() {
        let (mut client, harness, mut report, mut rx) = restored_order_harness(true, true);
        let client_order_id = report.client_order_id.unwrap();
        let order = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .clone();
        let amend = restored_amend_command(&harness, &order, None, Some(Price::from("30010.0")));
        let request_id = "fast-amend-with-applied-fill";
        register_restored_amend(&client, &amend, request_id);

        let trade_id = TradeId::from("T-FAST-APPLIED-BEFORE-REST");
        dispatch_restored(&client, &restored_execution(&report, trade_id, "0", true));
        AsyncRunner::handle_exec_event(rx.try_recv().unwrap());
        assert_eq!(
            harness
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Filled
        );
        assert!(rx.try_recv().is_err());

        report.order_status = OrderStatus::Filled;
        report.filled_qty = Quantity::from("0.010");
        reconcile_report(&client, &report);
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert!(rx.try_recv().is_err());

        let response = amend_refusal(request_id, None);
        let topic = get_event_order_topic(order.strategy_id());
        let (tx, mut published) = tokio::sync::mpsc::unbounded_channel();
        let handler =
            TypedHandler::from(move |event: &OrderEventAny| tx.send(event.clone()).unwrap());
        msgbus::subscribe_order_events(topic.into(), handler.clone(), None);
        let closed_event_count = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .event_count();
        dispatch_restored(&client, &response);

        let outcome = rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = &outcome else {
            panic!("expected the price amendment refusal after the applied trade");
        };

        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.venue_order_id, Some(report.venue_order_id));
        assert_eq!(event.trader_id, client.core.trader_id);
        assert_eq!(event.strategy_id, order.strategy_id());
        assert_eq!(event.instrument_id, order.instrument_id());
        assert_eq!(event.account_id, order.account_id());
        assert_eq!(event.causation_id, Some(amend.command_id));
        assert_eq!(event.reason.as_str(), "Order does not exist");
        assert!(!event.reconciliation);
        AsyncRunner::handle_exec_event(outcome);
        let cache = harness.cache().borrow();
        let closed = cache.order(&client_order_id).unwrap();
        assert_eq!(closed.status(), OrderStatus::Filled);
        assert_eq!(closed.event_count(), closed_event_count);
        assert!(published.try_recv().is_err());
        msgbus::unsubscribe_order_events(topic.into(), &handler);
        dispatch_restored(&client, &response);
        assert!(rx.try_recv().is_err());
        client.stop().unwrap();
    }

    #[rstest]
    #[case::binding_learned_after_send(false, None, false, true, false)]
    #[case::acceptance_before_send(true, None, false, true, false)]
    #[case::same_quantity_price_update(true, Some("0.010"), false, true, false)]
    #[case::different_initiating_strategy(false, None, true, true, false)]
    #[case::unrelated_command(false, None, false, false, false)]
    #[case::lower_upsize_confirmed(true, Some("0.015"), false, true, false)]
    #[case::upsize_below_pending_fill_limit(true, Some("0.015"), false, true, true)]
    fn test_ws_amend_upsize_before_native_acceptance(
        #[case] accept_before_send: bool,
        #[case] quantity_update: Option<&str>,
        #[case] different_strategy: bool,
        #[case] correlated: bool,
        #[case] other_upsize: bool,
    ) {
        let (mut client, harness, mut report, mut rx) = restored_order_harness(false, false);
        let client_order_id = report.client_order_id.unwrap();
        let order = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .clone();

        let initiating_strategy = if different_strategy {
            StrategyId::from("AMEND-OTHER")
        } else {
            order.strategy_id()
        };

        let confirmed_qty = quantity_update.map_or(order.quantity(), Quantity::from);
        if confirmed_qty > order.quantity() {
            restored_amend_command(&harness, &order, Some(confirmed_qty), None);
        }

        let mut amend = restored_amend_command_as(
            &harness,
            &order,
            initiating_strategy,
            Some(Quantity::from("0.020")),
            None,
        );
        let other = other_upsize
            .then(|| restored_amend_command(&harness, &order, Some(Quantity::from("0.025")), None));
        let other_request = "other-amend-before-native-acceptance";
        assert_eq!(amend.strategy_id, initiating_strategy);
        let request_id = "amend-before-native-acceptance";
        assert_eq!(amend.venue_order_id, None);
        assert_eq!(harness.cache().borrow().client_id(&client_order_id), None);

        if accept_before_send {
            let accepted = TestOrderEventStubs::accepted(
                &order,
                client.core.account_id,
                report.venue_order_id,
            );
            harness.exec_engine().borrow_mut().process(&accepted);
            let cache = harness.cache().borrow();
            let order = cache.order(&client_order_id).unwrap();
            assert_eq!(order.status(), OrderStatus::Accepted);
            assert!(!order.has_pending_update_command());
            assert!(order.has_pending_quantity_upsizes());
        }

        if quantity_update.is_some() {
            let ts = report.ts_last;

            let update = OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                confirmed_qty,
                UUID4::new(),
                ts,
                ts,
                false,
                Some(report.venue_order_id),
                Some(client.core.account_id),
                Some(Price::from("30001.0")),
                None,
                None,
                false,
                None,
            );

            harness
                .exec_engine()
                .borrow_mut()
                .process(&OrderEventAny::Updated(update));
            let cache = harness.cache().borrow();
            let order = cache.order(&client_order_id).unwrap();
            assert_eq!(order.price(), Some(Price::from("30001.0")));
            assert_eq!(order.quantity(), confirmed_qty);

            let limit = if other_upsize { "0.025" } else { "0.020" };
            assert_eq!(order.pending_fill_quantity_limit(), Quantity::from(limit));
            assert!(order.has_pending_quantity_upsizes());
            report.quantity = confirmed_qty;
        }

        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );

        if !correlated {
            amend.command_id = UUID4::new();
        }

        let requests = [(request_id, Some(&amend)), (other_request, other.as_ref())];
        let requests = requests
            .into_iter()
            .filter_map(|(id, command)| command.map(|command| (id, command)));

        for (request_id, command) in requests.clone() {
            register_restored_amend(&client, command, request_id);
        }

        reconcile_report(&client, &report);

        let trade_id = TradeId::from("T-AMEND-PRE-ACK");
        let mut execution = restored_execution(&report, trade_id, "0", false);

        let BybitWsMessage::AccountExecution(message) = &mut execution else {
            unreachable!();
        };

        message.data[0].exec_qty = confirmed_qty.to_string();
        dispatch_restored(&client, &execution);

        if !accept_before_send {
            let accept = rx.try_recv().unwrap();
            assert!(
                matches!(&accept, ExecutionEvent::Order(OrderEventAny::Accepted(event))
                    if event.client_order_id == client_order_id && event.venue_order_id == report.venue_order_id)
            );
            AsyncRunner::handle_exec_event(accept);
        }

        let fill = rx.try_recv().unwrap();
        assert!(
            matches!(&fill, ExecutionEvent::Order(OrderEventAny::Filled(event))
                if event.trade_id == trade_id && event.last_qty == confirmed_qty)
        );
        AsyncRunner::handle_exec_event(fill);
        assert!(rx.try_recv().is_err());
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert_eq!(
            harness
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::PartiallyFilled
        );

        if !correlated {
            dispatch_restored(
                &client,
                &amend_refusal(request_id, Some(report.venue_order_id)),
            );
            assert!(rx.try_recv().is_err());
            let cache = harness.cache().borrow();
            let order = cache.order(&client_order_id).unwrap();
            assert_eq!(order.status(), OrderStatus::PartiallyFilled);
            assert!(order.has_pending_quantity_upsizes());
            assert_eq!(order.trade_ids(), vec![&trade_id]);
            client.stop().unwrap();
            return;
        }

        for (request_id, command) in requests {
            dispatch_restored(
                &client,
                &amend_refusal(request_id, Some(report.venue_order_id)),
            );
            let outcome = rx.try_recv().unwrap();

            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = &outcome else {
                panic!("expected the definitive amendment refusal");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(report.venue_order_id));
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(event.causation_id, Some(command.command_id));
            AsyncRunner::handle_exec_event(outcome);
        }

        let cache = harness.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.trade_ids(), vec![&trade_id]);
        assert_eq!(order.filled_qty(), confirmed_qty);
        assert_eq!(order.status(), OrderStatus::Filled);
        client.stop().unwrap();
    }

    #[rstest]
    #[case::private_cancellation(false, false)]
    #[case::fast_cancellation_waiting_for_trades(false, true)]
    #[case::accepted_cancellation_report(true, false)]
    fn test_ws_amend_refusal_after_cancel_confirmation_is_retired(
        #[case] rest: bool,
        #[case] fast: bool,
    ) {
        let (mut client, harness, mut report, mut rx) = restored_order_harness(fast, true);
        let client_order_id = report.client_order_id.unwrap();
        let order = harness
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .clone();
        let amend = restored_amend_command(&harness, &order, Some(Quantity::from("0.020")), None);
        let request_id = "pending-amend-at-cancellation";
        register_restored_amend(&client, &amend, request_id);
        let topic = get_event_order_topic(order.strategy_id());
        let (tx, mut published) = tokio::sync::mpsc::unbounded_channel();
        let handler =
            TypedHandler::from(move |event: &OrderEventAny| tx.send(event.clone()).unwrap());
        msgbus::subscribe_order_events(topic.into(), handler.clone(), None);

        if rest {
            report.order_status = OrderStatus::Canceled;
            reconcile_report(&client, &report);
            assert_eq!(
                harness
                    .cache()
                    .borrow()
                    .order(&client_order_id)
                    .unwrap()
                    .status(),
                OrderStatus::PendingUpdate
            );
        } else {
            let mut message =
                restored_order_message(BybitOrderStatus::Canceled, "30000", "1700000006000");

            let BybitWsMessage::AccountOrder(cancel) = &mut message else {
                unreachable!()
            };

            cancel.data[0].cum_exec_qty = if fast { "0.005" } else { "0" }.to_string();
            dispatch_restored(&client, &message);
            let event = rx.try_recv().unwrap();
            assert!(matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::Canceled(_))
            ));
            AsyncRunner::handle_exec_event(event);
            assert!(matches!(
                published.try_recv().unwrap(),
                OrderEventAny::Canceled(_)
            ));
            assert_eq!(
                harness
                    .cache()
                    .borrow()
                    .order(&client_order_id)
                    .unwrap()
                    .status(),
                OrderStatus::Canceled
            );
        }

        assert_eq!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id),
            fast
        );

        let response = amend_refusal(request_id, None);
        dispatch_restored(&client, &response);
        assert!(rx.try_recv().is_err());
        assert!(published.try_recv().is_err());
        msgbus::unsubscribe_order_events(topic.into(), &handler);
        client.stop().unwrap();
    }

    fn reconcile_report(client: &BybitExecutionClient, report: &OrderStatusReport) {
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            report,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );
    }

    fn cache_reconciliation_order_identity(
        account_id: AccountId,
        core: Option<&ExecutionClientCore>,
        state: &WsDispatchState,
        report: &OrderStatusReport,
        instruments: &AHashMap<Ustr, InstrumentAny>,
        emitter: &ExecutionEventEmitter,
    ) {
        super::cache_reconciliation_order_identity(
            account_id,
            core,
            state,
            report,
            false,
            instruments,
            emitter,
        )
        .unwrap();
    }

    fn restored_order_message(
        status: BybitOrderStatus,
        price: &str,
        updated_time: &str,
    ) -> BybitWsMessage {
        let json = load_test_json("ws_account_order.json");
        let mut msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        msg.data[0].order_status = status;
        msg.data[0].price = price.to_string();
        msg.data[0].updated_time = updated_time.to_string();
        BybitWsMessage::AccountOrder(msg)
    }

    fn dispatch_restored(client: &BybitExecutionClient, message: &BybitWsMessage) {
        dispatch_ws_message(
            message,
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
    }

    fn apply_dispatched_events(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        order: &mut OrderAny,
    ) -> Vec<&'static str> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(match &event {
                ExecutionEvent::Order(OrderEventAny::Accepted(_)) => "accepted",
                ExecutionEvent::Order(OrderEventAny::Triggered(_)) => "triggered",
                ExecutionEvent::Order(OrderEventAny::Canceled(_)) => "canceled",
                ExecutionEvent::Order(OrderEventAny::Rejected(_)) => "rejected",
                ExecutionEvent::Order(OrderEventAny::Updated(_)) => "updated",
                ExecutionEvent::Order(OrderEventAny::Filled(_)) => "filled",
                ExecutionEvent::Report(ExecutionReport::Fill(_)) => "fill_report",
                other => panic!("unexpected event {other:?}"),
            });

            if let ExecutionEvent::Order(event) = event {
                order.apply(event).unwrap();
            }
        }

        events
    }

    #[rstest]
    #[case::single_discard(true, false)]
    #[case::bulk_discard(false, false)]
    #[case::single_finish(true, true)]
    #[case::bulk_finish(false, true)]
    #[tokio::test]
    async fn test_closed_report_collection_preserves_pending_command_identity(
        #[case] single: bool,
        #[case] accepted: bool,
        #[values(PendingOperation::Cancel, PendingOperation::Amend)] operation: PendingOperation,
    ) {
        let client_order_id = ClientOrderId::from("client-open-1");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let report =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Accepted, None);
        let json = crate::common::testing::load_test_json("http_get_orders_realtime.json");
        let mut orders: serde_json::Value = serde_json::from_str(&json).unwrap();
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        orders["result"]["list"][0]["orderStatus"] = serde_json::json!("Cancelled");
        orders["result"]["list"][0]["orderId"] = serde_json::json!(report.venue_order_id.as_str());
        let (mut client, cache, server) = order_report_client(orders).await;
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("3930.41"))
            .build();
        let event =
            TestOrderEventStubs::accepted(&order, client.core.account_id, report.venue_order_id);
        order.apply(event).unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &report,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );
        client.dispatch_state.pending_requests.insert(
            "late-command".to_string(),
            (
                vec![client_order_id],
                vec![Some(report.venue_order_id)],
                operation,
                Vec::new(),
                None,
            ),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let task = if single {
            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(instrument_id),
                Some(client_order_id),
                Some(report.venue_order_id),
                None,
                None,
                None,
            );
            let task = client.generate_order_status_report_task(&command).unwrap();
            ExecutionReportTask {
                collection: task.collection,
                finish: Box::new(move || Ok((task.finish)()?.into_iter().collect::<Vec<_>>())),
            }
        } else {
            let command = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                false,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            );
            client.generate_order_status_reports_task(&command).unwrap()
        };

        tokio::spawn(task.collection).await.unwrap();
        assert!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );

        if accepted {
            let reports = (task.finish)().unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].order_status, OrderStatus::Canceled);
        } else {
            drop(task.finish);
        }

        #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
        let ret_code = 110001;
        let json = crate::common::testing::load_test_json("ws_order_response.json");
        let mut response: serde_json::Value = serde_json::from_str(&json).unwrap();
        response["op"] = serde_json::json!(match operation {
            PendingOperation::Cancel => "order.cancel",
            PendingOperation::Amend => "order.amend",
            PendingOperation::Place => unreachable!(),
        });
        response["retCode"] = serde_json::json!(ret_code);
        response["retMsg"] = serde_json::json!("Order does not exist.");
        response["reqId"] = serde_json::json!("late-command");
        response["data"]["orderLinkId"] = serde_json::json!(client_order_id.as_str());
        response["data"]["orderId"] = serde_json::json!(report.venue_order_id.as_str());
        let response = serde_json::from_value(response).unwrap();
        let message = crate::websocket::messages::BybitWsMessage::OrderResponse(response);
        dispatch_ws_message(
            &message,
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
        assert_eq!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id),
            !accepted
        );
        assert!(client.dispatch_state.pending_requests.is_empty());

        if accepted {
            assert!(rx.try_recv().is_err());
        } else {
            let ExecutionEvent::Order(event) = rx.try_recv().unwrap() else {
                panic!("expected delayed command rejection");
            };

            let (reason, reconciliation) = match (operation, &event) {
                (PendingOperation::Cancel, OrderEventAny::CancelRejected(event)) => {
                    (event.reason, event.reconciliation)
                }
                (PendingOperation::Amend, OrderEventAny::ModifyRejected(event)) => {
                    (event.reason, event.reconciliation)
                }
                _ => panic!("unexpected rejection event: {event:?}"),
            };

            assert_eq!(event.trader_id(), client.core.trader_id);
            assert_eq!(event.account_id(), Some(client.core.account_id));
            assert_eq!(event.client_order_id(), client_order_id);
            assert_eq!(event.venue_order_id(), Some(report.venue_order_id));
            assert_eq!(event.instrument_id(), instrument_id);
            assert_eq!(event.strategy_id(), order.strategy_id());
            assert_eq!(reason.as_str(), "Order does not exist.");
            assert!(!reconciliation);
            assert!(rx.try_recv().is_err());
        }

        server.abort();
    }

    #[rstest]
    #[case::single(true)]
    #[case::bulk(false)]
    #[tokio::test]
    async fn test_open_report_finalization_uses_current_core(#[case] single: bool) {
        let orders = serde_json::from_str(&crate::common::testing::load_test_json(
            "http_get_orders_realtime.json",
        ))
        .unwrap();
        let (client, cache, server) = order_report_client(orders).await;
        let client_order_id = ClientOrderId::from("client-open-1");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");

        let task = if single {
            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(instrument_id),
                Some(client_order_id),
                Some(VenueOrderId::from("open-order-1")),
                None,
                None,
                None,
            );
            let task = client.generate_order_status_report_task(&command).unwrap();
            ExecutionReportTask {
                collection: task.collection,
                finish: Box::new(move || Ok((task.finish)()?.into_iter().collect::<Vec<_>>())),
            }
        } else {
            let command = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                false,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            );
            client.generate_order_status_reports_task(&command).unwrap()
        };

        tokio::spawn(task.collection).await.unwrap();
        assert!(client.dispatch_state.order_identities.is_empty());
        let strategy_id = StrategyId::from("LATE_OWNER-007");
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.027"))
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let reports = (task.finish)().unwrap();

        assert_eq!(reports[0].client_order_id, Some(client_order_id));
        let identity = client
            .dispatch_state
            .order_identities
            .get(&client_order_id)
            .unwrap();
        assert_eq!(
            (
                identity.instrument_id,
                identity.strategy_id,
                identity.order_side,
                identity.order_type,
                identity.venue_position_id
            ),
            (
                instrument_id,
                strategy_id,
                OrderSide::Sell,
                OrderType::Market,
                None
            ),
        );
        server.abort();
    }

    #[rstest]
    #[case::single(true)]
    #[case::bulk(false)]
    #[tokio::test]
    async fn test_order_report_collection_error_preserves_identity(#[case] single: bool) {
        let response = serde_json::json!({
            "retCode": 10001, "retMsg": "report collection failure", "result": {"list": []},
            "retExtInfo": {}, "time": 1_761_355_905_610_u64,
        });
        let (client, _, server) = order_report_client(response).await;
        let client_order_id = ClientOrderId::from("client-open-1");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let strategy_id = StrategyId::from("ERROR_OWNER-009");
        client.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id,
                order_side: OrderSide::Sell,
                order_type: OrderType::Market,
                venue_position_id: Some(PositionId::from("ERROR-POSITION")),
            },
        );

        let single_command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(client_order_id),
            Some(VenueOrderId::from("open-order-1")),
            None,
            None,
            None,
        );

        let bulk_command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        );

        for fused in [false, true] {
            let error = if fused {
                if single {
                    client
                        .generate_order_status_report(&single_command)
                        .await
                        .unwrap_err()
                } else {
                    client
                        .generate_order_status_reports(&bulk_command)
                        .await
                        .unwrap_err()
                }
            } else if single {
                let task = client
                    .generate_order_status_report_task(&single_command)
                    .unwrap();

                tokio::spawn(task.collection).await.unwrap();
                (task.finish)().unwrap_err()
            } else {
                let task = client
                    .generate_order_status_reports_task(&bulk_command)
                    .unwrap();

                tokio::spawn(task.collection).await.unwrap();
                (task.finish)().unwrap_err()
            };

            let error = error.downcast_ref::<BybitHttpError>().unwrap();
            assert!(
                matches!(error, BybitHttpError::BybitError { error_code: 10001, message } if message == "report collection failure")
            );
            let identity = client
                .dispatch_state
                .order_identities
                .get(&client_order_id)
                .unwrap();
            assert_eq!(
                (
                    identity.instrument_id,
                    identity.strategy_id,
                    identity.order_side,
                    identity.order_type,
                    identity.venue_position_id
                ),
                (
                    instrument_id,
                    strategy_id,
                    OrderSide::Sell,
                    OrderType::Market,
                    Some(PositionId::from("ERROR-POSITION"))
                ),
            );
        }

        server.abort();
    }

    #[rstest]
    #[case::both_match(Some("ETHUSDT-LINEAR.BYBIT"), Some("client-open-1"), Some("open-order-1"), Some(("client-open-1", "open-order-1")))]
    #[case::crossed_identifiers(
        Some("ETHUSDT-LINEAR.BYBIT"),
        Some("client-open-1"),
        Some("open-order-2"),
        None
    )]
    #[case::client_only(Some("ETHUSDT-LINEAR.BYBIT"), Some("client-open-2"), None, Some(("client-open-2", "open-order-2")))]
    #[case::venue_only(Some("ETHUSDT-LINEAR.BYBIT"), None, Some("open-order-2"), Some(("client-open-2", "open-order-2")))]
    #[tokio::test]
    async fn test_single_report_task_preserves_lookup_filters(
        #[case] instrument: Option<&str>,
        #[case] client_order_id: Option<&str>,
        #[case] venue_order_id: Option<&str>,
        #[case] expected: Option<(&str, &str)>,
    ) {
        let orders = serde_json::from_str(&crate::common::testing::load_test_json(
            "http_get_orders_realtime.json",
        ))
        .unwrap();
        let (client, _, server) = order_report_client(orders).await;

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            instrument.map(InstrumentId::from),
            client_order_id.map(ClientOrderId::from),
            venue_order_id.map(VenueOrderId::from),
            None,
            None,
            None,
        );
        let task = client.generate_order_status_report_task(&command).unwrap();
        tokio::spawn(task.collection).await.unwrap();

        let report = (task.finish)().unwrap();

        assert_eq!(
            report.map(|report| (report.client_order_id, report.venue_order_id)),
            expected.map(|(client, venue)| (
                Some(ClientOrderId::from(client)),
                VenueOrderId::from(venue)
            )),
        );
        server.abort();
    }

    #[rstest]
    #[case::recent_absence(false, Some(23), None, None)]
    #[case::expired_absence(
        false,
        Some(24),
        None,
        Some(
            "Bybit terminal order history cannot establish absence outside its 24-hour retention"
        )
    )]
    #[case::unknown_age(
        false,
        None,
        None,
        Some(
            "Bybit terminal order history cannot establish absence outside its 24-hour retention"
        )
    )]
    #[case::failed_history(
        false,
        Some(23),
        Some("failed"),
        Some("Bybit error 10001: terminal history unavailable")
    )]
    #[case::malformed_history(
        false,
        Some(23),
        Some("malformed"),
        Some(
            "Failed to parse order.qty='not-a-number' as Decimal: Invalid decimal: unknown character"
        )
    )]
    #[case::matched_during_failure(true, Some(23), Some("failed"), None)]
    #[tokio::test]
    async fn test_single_report_requires_complete_history_for_absence(
        #[case] found: bool,
        #[case] age_hours: Option<u64>,
        #[case] history_failure: Option<&str>,
        #[case] error: Option<&str>,
    ) {
        let mut realtime: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let mut malformed = realtime.clone();
        malformed["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        malformed["result"]["list"][0]["orderStatus"] = serde_json::json!("Cancelled");
        malformed["result"]["list"][0]["qty"] = serde_json::json!("not-a-number");
        realtime["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(usize::from(found));
        let mut empty = realtime.clone();
        empty["result"]["list"] = serde_json::json!([]);

        let terminal = match history_failure {
            Some("failed") => {
                serde_json::json!({"retCode": 10001, "retMsg": "terminal history unavailable", "result": {}})
            }
            Some("malformed") => malformed,
            None => empty.clone(),
            failure => panic!("Unexpected history failure {failure:?}"),
        };

        let history = get(move |Query(params): Query<AHashMap<String, String>>| {
            let response = if params.contains_key("orderStatus") {
                terminal.clone()
            } else {
                empty.clone()
            };

            std::future::ready(Json(response))
        });

        let (mut client, cache, server) = order_report_client_with_history(
            realtime,
            Router::new(),
            history,
            BybitEnvironment::Mainnet,
        )
        .await;
        let now = UnixNanos::from(1_801_234_560_000 * NANOSECONDS_IN_MILLISECOND);
        client.clock = Box::leak(Box::new(AtomicTime::new(false, now)));
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let client_order_id = ClientOrderId::from("client-open-1");
        let venue_order_id = VenueOrderId::from("open-order-1");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.01"))
            .price(Price::from("3930.41"))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();

        if let Some(age_hours) = age_hours {
            let mut submitted = TestOrderEventStubs::submitted(&order, client.core.account_id);
            if let OrderEventAny::Submitted(event) = &mut submitted {
                event.ts_event = now.saturating_sub(DurationNanos::from_hours(age_hours));
            }

            cache.borrow_mut().update_order(&submitted).unwrap();
        }

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            now,
            Some(instrument_id),
            Some(client_order_id),
            Some(venue_order_id),
            None,
            None,
            None,
        );

        let result = client.generate_order_status_report(&command).await;

        if let Some(error) = error {
            assert_eq!(result.unwrap_err().to_string(), error);
        } else {
            assert_eq!(
                result
                    .unwrap()
                    .map(|report| (report.venue_order_id, report.order_status)),
                found.then_some((venue_order_id, OrderStatus::Accepted)),
            );
        }

        server.abort();
    }

    #[rstest]
    #[case::missing(None, 4)]
    #[case::realtime(Some(OrderStatus::Accepted), 2)]
    #[case::ordinary_history(Some(OrderStatus::Filled), 3)]
    #[tokio::test]
    async fn test_demo_targeted_order_history(
        #[case] expected_status: Option<OrderStatus>,
        #[case] expected_history_queries: usize,
    ) {
        let mut realtime: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let mut history: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_history_empty.json")).unwrap();

        if expected_status == Some(OrderStatus::Filled) {
            let mut order = realtime["result"]["list"][0].clone();
            order["orderStatus"] = serde_json::json!("Filled");
            order["cumExecQty"] = order["qty"].clone();
            order["avgPrice"] = order["price"].clone();
            history["result"]["list"] = serde_json::json!([order]);
        }

        realtime["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(usize::from(expected_status == Some(OrderStatus::Accepted)));
        let queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);

        let history = get(move |Query(mut params): Query<AHashMap<String, String>>| {
            let history = history.clone();
            let recorded = Arc::clone(&recorded);
            async move {
                recorded.lock().await.push(params.remove("orderStatus"));
                Json(history)
            }
        });

        let (client, _, server) = order_report_client_with_history(
            realtime,
            Router::new(),
            history,
            BybitEnvironment::Demo,
        )
        .await;
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let client_order_id = ClientOrderId::from("client-open-1");
        let venue_order_id = VenueOrderId::from("open-order-1");

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(client_order_id),
            Some(venue_order_id),
            None,
            None,
            None,
        );

        let result = client.generate_order_status_report(&command).await;
        let query = client
            .http_client
            .query_order(
                client.core.account_id,
                BybitProductType::Linear,
                instrument_id,
                Some(client_order_id),
                Some(venue_order_id),
            )
            .await;

        for report in [result, query] {
            if let Some(status) = expected_status {
                let report = report.unwrap().unwrap();
                assert_eq!(report.client_order_id, Some(client_order_id));
                assert_eq!(report.venue_order_id, venue_order_id);
                assert_eq!(report.instrument_id, instrument_id);
                assert_eq!(report.order_status, status);
            } else {
                assert_eq!(
                    report.unwrap_err().to_string(),
                    "Bybit Demo terminal order history is unavailable",
                );
            }
        }

        assert_eq!(*queries.lock().await, vec![None; expected_history_queries]);
        server.abort();
    }

    #[rstest]
    #[case::demo(BybitEnvironment::Demo, false)]
    #[case::mainnet(BybitEnvironment::Mainnet, true)]
    #[case::testnet(BybitEnvironment::Testnet, true)]
    #[tokio::test]
    async fn test_mass_status_order_history_by_environment(
        #[case] environment: BybitEnvironment,
        #[case] terminal_history: bool,
    ) {
        let now_ms = 1_801_234_560_000;
        let now = UnixNanos::from(now_ms * NANOSECONDS_IN_MILLISECOND);
        let lookback_mins = 5;
        let mut realtime: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        realtime["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        let mut ordinary_order = realtime["result"]["list"][0].clone();
        ordinary_order["orderId"] = serde_json::json!("ordinary");
        ordinary_order["orderLinkId"] = serde_json::json!("client-ordinary");
        ordinary_order["orderStatus"] = serde_json::json!("Filled");
        ordinary_order["cumExecQty"] = ordinary_order["qty"].clone();
        ordinary_order["avgPrice"] = ordinary_order["price"].clone();
        ordinary_order["updatedTime"] = serde_json::json!(now_ms.to_string());
        let mut terminal_order = ordinary_order.clone();
        terminal_order["orderId"] = serde_json::json!("terminal");
        terminal_order["orderLinkId"] = serde_json::json!("client-terminal");
        terminal_order["orderStatus"] = serde_json::json!("Cancelled");
        terminal_order["cumExecQty"] = serde_json::json!("0");
        terminal_order["avgPrice"] = serde_json::json!("");

        let empty: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_history_empty.json")).unwrap();
        let mut ordinary = empty.clone();
        ordinary["result"]["list"] = serde_json::json!([ordinary_order]);
        let mut terminal = empty.clone();
        terminal["result"]["list"] = serde_json::json!([terminal_order]);
        let order_statuses = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&order_statuses);

        let history = get(move |Query(mut params): Query<AHashMap<String, String>>| {
            let status = params.remove("orderStatus");
            let response = if status.is_some() {
                terminal.clone()
            } else {
                ordinary.clone()
            };

            let recorded = Arc::clone(&recorded);
            async move {
                recorded.lock().await.push(status);
                Json(response)
            }
        });

        let fills = empty.clone();
        let router = Router::new()
            .route(
                "/v5/execution/list",
                get(move || std::future::ready(Json(fills.clone()))),
            )
            .route(
                "/v5/position/list",
                get(move || std::future::ready(Json(empty.clone()))),
            );
        let (mut client, _, server) =
            order_report_client_with_history(realtime, router, history, environment).await;
        client.clock = Box::leak(Box::new(AtomicTime::new(false, now)));

        let mass = client
            .generate_mass_status(Some(lookback_mins))
            .await
            .unwrap()
            .unwrap();
        let reports = mass.order_reports();
        let statuses = order_statuses.lock().await;
        let statuses: Vec<_> = statuses.iter().map(Option::as_deref).collect();

        let expected_statuses = if terminal_history {
            let terminal = Some("Cancelled,Rejected,Deactivated");
            [None, None, terminal, terminal].repeat(2)
        } else {
            vec![None; 4]
        };

        assert_eq!(statuses, expected_statuses);
        assert_eq!(
            mass.lookback_start(),
            Some(now - DurationNanos::from_mins(lookback_mins))
        );
        assert_eq!(mass.reports_complete(), terminal_history);
        assert_eq!(reports.len(), 2 + usize::from(terminal_history));
        assert_eq!(
            reports[&VenueOrderId::from("open-order-1")].order_status,
            OrderStatus::Accepted
        );
        assert_eq!(
            reports[&VenueOrderId::from("ordinary")].order_status,
            OrderStatus::Filled
        );
        assert_eq!(
            reports
                .get(&VenueOrderId::from("terminal"))
                .map(|report| report.order_status),
            terminal_history.then_some(OrderStatus::Canceled),
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_single_report_missing_instrument_returns_error() {
        let orders = serde_json::from_str(&crate::common::testing::load_test_json(
            "http_get_orders_realtime.json",
        ))
        .unwrap();
        let (client, _, server) = order_report_client(orders).await;

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(ClientOrderId::from("client-open-1")),
            Some(VenueOrderId::from("open-order-1")),
            None,
            None,
            None,
        );

        for fused in [false, true] {
            let error = if fused {
                client
                    .generate_order_status_report(&command)
                    .await
                    .unwrap_err()
            } else {
                let task = client.generate_order_status_report_task(&command).unwrap();
                tokio::spawn(task.collection).await.unwrap();
                (task.finish)().unwrap_err()
            };

            assert_eq!(
                error.to_string(),
                format!("generate_order_status_report requires instrument_id: {command}"),
            );
        }

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_single_report_parse_failure_returns_error() {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        orders["result"]["list"][0]["qty"] = serde_json::json!("not-a-number");
        let (client, _, server) = order_report_client(orders).await;

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
            Some(ClientOrderId::from("client-open-1")),
            Some(VenueOrderId::from("open-order-1")),
            None,
            None,
            None,
        );

        for fused in [false, true] {
            let error = if fused {
                client
                    .generate_order_status_report(&command)
                    .await
                    .unwrap_err()
            } else {
                let task = client.generate_order_status_report_task(&command).unwrap();
                tokio::spawn(task.collection).await.unwrap();
                (task.finish)().unwrap_err()
            };

            assert!(
                error
                    .to_string()
                    .contains("Failed to parse order.qty='not-a-number' as Decimal"),
                "error was: {error}",
            );
        }

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_single_report_nonmatching_parse_failure_returns_error() {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"][1]["qty"] = serde_json::json!("not-a-number");
        let (client, _, server) = order_report_client(orders).await;

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
            Some(ClientOrderId::from("client-open-1")),
            Some(VenueOrderId::from("open-order-1")),
            None,
            None,
            None,
        );

        for fused in [false, true] {
            let error = if fused {
                client
                    .generate_order_status_report(&command)
                    .await
                    .unwrap_err()
            } else {
                let task = client.generate_order_status_report_task(&command).unwrap();
                tokio::spawn(task.collection).await.unwrap();
                (task.finish)().unwrap_err()
            };

            assert!(
                error
                    .to_string()
                    .contains("Failed to parse order.qty='not-a-number' as Decimal"),
                "error was: {error}",
            );
        }

        server.abort();
    }

    #[rstest]
    #[case::unrestricted_miss("UNLOADEDUSDT", None, true)]
    #[case::explicit_miss("UNLOADEDUSDT", Some("UNLOADEDUSDT-LINEAR.BYBIT"), true)]
    #[case::excluded_miss("UNLOADEDUSDT", Some("ETHUSDT-LINEAR.BYBIT"), false)]
    #[case::excluded_cached("ETHUSDT", Some("BTCUSDT-LINEAR.BYBIT"), false)]
    #[case::unknown_identity("", Some("ETHUSDT-LINEAR.BYBIT"), true)]
    #[tokio::test]
    async fn test_bulk_order_reconciliation_scope(
        #[case] symbol: &str,
        #[case] scope: Option<&str>,
        #[case] fails: bool,
    ) {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        orders["result"]["list"][0]["symbol"] = serde_json::json!(symbol);
        let (mut client, _, server) = order_report_client(orders).await;
        client.config.load_ids = scope.map(|id| vec![InstrumentId::from(id)]);
        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .open_only(false)
            .build()
            .unwrap();

        let result = client.generate_order_status_reports(&command).await;
        if fails {
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains(if symbol.is_empty() {
                    "order symbol is empty"
                } else {
                    "not found in cache"
                }),
                "{error}"
            );
        } else {
            assert_eq!(result.unwrap(), vec![]);
        }

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_single_report_outside_scope_is_not_absence() {
        let orders = serde_json::from_str(&crate::common::testing::load_test_json(
            "http_get_orders_realtime.json",
        ))
        .unwrap();
        let (mut client, _, server) = order_report_client(orders).await;
        client.config.load_ids = Some(vec![InstrumentId::from("BTCUSDT-LINEAR.BYBIT")]);

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
            Some(ClientOrderId::from("client-open-1")),
            None,
            None,
            None,
            None,
        );

        let error = client
            .generate_order_status_report(&command)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "requested instrument ETHUSDT-LINEAR.BYBIT is outside reconciliation scope"
        );
        assert!(
            !client.provides_bulk_position_coverage(InstrumentId::from("ETHUSDT-LINEAR.BYBIT"))
        );
        assert!(client.provides_bulk_position_coverage(InstrumentId::from("BTCUSDT-LINEAR.BYBIT")));
        server.abort();
    }

    #[rstest]
    #[case::in_window(1_761_355_905_606, false)]
    #[case::before_window(1_761_355_905_605, true)]
    #[tokio::test]
    async fn test_mass_status_historical_order_completeness(
        #[case] updated_ms: u64,
        #[case] complete: bool,
    ) {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        orders["result"]["list"][0]["symbol"] = serde_json::json!("UNLOADEDUSDT");
        orders["result"]["list"][0]["orderStatus"] = serde_json::json!("Cancelled");
        orders["result"]["list"][0]["updatedTime"] = serde_json::json!(updated_ms.to_string());
        let mut fills: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        fills["result"]["list"] = serde_json::json!([]);
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        let (mut client, _, server) = mass_status_client(fills, false, Some(orders), None).await;
        let cutoff = UnixNanos::from(1_761_355_905_606 * NANOSECONDS_IN_MILLISECOND);
        let now = cutoff + DurationNanos::try_from_mins(5).unwrap();
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            now + DurationNanos::new(123),
        )));

        let mass = client.generate_mass_status(Some(5)).await.unwrap().unwrap();

        assert_eq!(mass.lookback_start(), Some(cutoff));
        assert_eq!(mass.reports_complete(), complete);
        assert_eq!(mass.order_reports().len(), 0);
        assert_eq!(mass.fill_reports().len(), 0);
        assert_eq!(mass.position_reports().len(), 0);
        server.abort();
    }

    #[rstest]
    #[case::empty(5, 0, false, false, true)]
    #[case::below_cap(5, 9_999, false, false, true)]
    #[case::at_cap(5, 10_000, false, false, false)]
    #[case::failed_page(5, 51, true, false, false)]
    #[case::retention_boundary(1_440, 51, false, false, false)]
    #[case::ages_past_retention(1_439, 51, false, true, false)]
    #[tokio::test]
    async fn test_bounded_mass_status_terminal_history(
        #[case] lookback_mins: u64,
        #[case] terminal_count: usize,
        #[case] fail_second_page: bool,
        #[case] age_in_flight: bool,
        #[case] complete: bool,
    ) {
        let now_ms = 1_801_234_560_000;
        let now = UnixNanos::from(now_ms * NANOSECONDS_IN_MILLISECOND);
        let cutoff = now.saturating_sub(DurationNanos::from_mins(lookback_mins));
        let clock: &'static AtomicTime = Box::leak(Box::new(AtomicTime::new(false, now)));
        let queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);

        let mut realtime: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        let active = realtime["result"]["list"][0].clone();
        realtime["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(usize::from(terminal_count > 0));
        realtime["result"]["nextPageCursor"] = serde_json::json!("");

        let mut ordinary = active.clone();
        ordinary["orderStatus"] = serde_json::json!("Filled");
        ordinary["cumExecQty"] = ordinary["qty"].clone();
        ordinary["avgPrice"] = ordinary["price"].clone();
        ordinary["orderId"] = serde_json::json!("ordinary");
        ordinary["orderLinkId"] = serde_json::json!("client-ordinary");
        ordinary["updatedTime"] =
            serde_json::json!((cutoff.as_u64() / NANOSECONDS_IN_MILLISECOND).to_string());
        let empty = serde_json::json!({
            "retCode": 0, "retMsg": "OK", "result": {"list": [], "nextPageCursor": ""},
            "retExtInfo": {}, "time": now_ms
        });
        let empty_history = empty.clone();
        let empty_fills = empty.clone();
        let mut ordinary_history = empty.clone();
        let ordinary_rows = (terminal_count > 0)
            .then_some(ordinary)
            .into_iter()
            .collect::<Vec<_>>();
        ordinary_history["result"]["list"] = serde_json::json!(ordinary_rows);

        let router = Router::new()
            .route(
                "/v5/order/realtime",
                get(move || std::future::ready(Json(realtime.clone()))),
            )
            .route(
                "/v5/order/history",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let active = active.clone();
                    let ordinary_history = ordinary_history.clone();
                    let mut response = empty_history.clone();
                    let recorded = Arc::clone(&recorded);

                    async move {
                        assert_eq!(params.get("startTime"), None);
                        assert_eq!(params.get("endTime"), None);

                        if params.get("settleCoin").map(String::as_str) != Some("USDT")
                            || params.contains_key("orderFilter")
                        {
                            return Json(response);
                        }

                        let Some(status) = params.get("orderStatus") else {
                            return Json(ordinary_history);
                        };

                        assert_eq!(status, "Cancelled,Rejected,Deactivated");
                        assert_eq!(params.get("limit").map(String::as_str), Some("50"));
                        let offset = params.get("cursor").map_or(0, |cursor| cursor.parse::<usize>().unwrap());
                        recorded.lock().await.push(offset);

                        if offset == 50 && age_in_flight {
                            clock.set_time(now + DurationNanos::from_mins(1));
                        }

                        if offset == 50 && fail_second_page {
                            return Json(serde_json::json!({"retCode": 10001, "retMsg": "terminal page failed", "result": {}}));
                        }

                        let end = (offset + 50).min(terminal_count);

                        let rows: Vec<_> = (offset..end).map(|index| {
                            let mut row = active.clone();
                            row["orderId"] = serde_json::json!(format!("terminal-{index}"));
                            row["orderLinkId"] = serde_json::json!(format!("client-terminal-{index}"));
                            row["orderStatus"] = serde_json::json!(["Cancelled", "Rejected", "Deactivated"][index % 3]);
                            row["updatedTime"] = serde_json::json!(now_ms.to_string());
                            row
                        }).collect();

                        response["result"]["list"] = serde_json::json!(rows);
                        if end < terminal_count {
                            response["result"]["nextPageCursor"] = serde_json::json!(end.to_string());
                        }

                        Json(response)
                    }
                }),
            )
            .route("/v5/execution/list", get(move || std::future::ready(Json(empty_fills.clone()))))
            .route("/v5/position/list", get(move || std::future::ready(Json(empty.clone()))));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, _) = test_execution_client();
        client.clock = clock;
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        client.http_client.cache_instrument(instrument.into());

        let mass = client
            .generate_mass_status(Some(lookback_mins))
            .await
            .unwrap()
            .unwrap();

        let returned_count = if fail_second_page { 50 } else { terminal_count };
        let reports = mass.order_reports();
        assert_eq!(mass.lookback_start(), Some(cutoff));
        assert_eq!(mass.reports_complete(), complete);
        assert_eq!(
            reports.len(),
            returned_count + 2 * usize::from(terminal_count > 0)
        );

        assert_eq!(
            reports
                .get(&VenueOrderId::from("open-order-1"))
                .map(|report| report.order_status),
            (terminal_count > 0).then_some(OrderStatus::Accepted),
        );
        assert_eq!(
            reports
                .get(&VenueOrderId::from("ordinary"))
                .map(|report| report.order_status),
            (terminal_count > 0).then_some(OrderStatus::Filled),
        );

        for index in 0..returned_count {
            let id = VenueOrderId::from(format!("terminal-{index}"));
            let expected = [
                OrderStatus::Canceled,
                OrderStatus::Rejected,
                OrderStatus::Canceled,
            ][index % 3];
            assert_eq!(reports[&id].order_status, expected);
        }

        let expected_offsets = (0..terminal_count.max(1)).step_by(50).collect::<Vec<_>>();
        assert_eq!(*queries.lock().await, expected_offsets);
        server.abort();
    }

    #[rstest]
    #[case::complete(None)]
    #[case::failed_history(Some("failed"))]
    #[case::capped_history(Some("capped"))]
    #[case::malformed_history(Some("malformed"))]
    #[tokio::test]
    async fn test_unbounded_mass_status_incomplete_history_keeps_spot_fills_order_only(
        #[case] history_failure: Option<&str>,
        #[values(true, false)] fill_reported: bool,
    ) {
        let now_ms: u64 = 1_801_234_560_000;
        let updated_ms = now_ms - 7_200_000;
        let exec_ms = updated_ms - 500;
        let empty = serde_json::json!({
            "retCode": 0, "retMsg": "OK", "result": {"list": [], "nextPageCursor": ""},
            "retExtInfo": {}, "time": now_ms
        });

        let realtime: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let mut filled = realtime["result"]["list"][0].clone();
        filled["orderId"] = serde_json::json!("spot-filled");
        filled["orderLinkId"] = serde_json::json!("client-spot-filled");
        filled["orderStatus"] = serde_json::json!("Filled");
        filled["leavesQty"] = serde_json::json!("0");
        filled["cumExecQty"] = filled["qty"].clone();
        filled["avgPrice"] = filled["price"].clone();
        filled["updatedTime"] = serde_json::json!(updated_ms.to_string());
        let mut canceled = realtime["result"]["list"][0].clone();
        canceled["orderId"] = serde_json::json!("spot-canceled");
        canceled["orderLinkId"] = serde_json::json!("client-spot-canceled");
        canceled["orderStatus"] = serde_json::json!("Cancelled");
        canceled["updatedTime"] = serde_json::json!((now_ms - 3_600_000).to_string());

        let mut ordinary = empty.clone();
        ordinary["result"]["list"] = serde_json::json!([filled]);

        let terminal = match history_failure {
            Some("failed") => serde_json::json!({
                "retCode": 10001, "retMsg": "terminal history unavailable", "result": {}
            }),
            Some("capped") => {
                let mut page = empty.clone();
                page["result"]["list"] = serde_json::json!(vec![canceled; 10_000]);
                page
            }
            Some("malformed") => {
                canceled["qty"] = serde_json::json!("not-a-number");
                let mut page = empty.clone();
                page["result"]["list"] = serde_json::json!([canceled]);
                page
            }
            None => empty.clone(),
            failure => panic!("Unexpected history failure {failure:?}"),
        };

        let mut executions = empty.clone();

        if fill_reported {
            let fixture: serde_json::Value =
                serde_json::from_str(&load_test_json("http_get_executions.json")).unwrap();
            let mut execution = fixture["result"]["list"][0].clone();
            execution["symbol"] = serde_json::json!("ETHUSDT");
            execution["orderId"] = serde_json::json!("spot-filled");
            execution["orderLinkId"] = serde_json::json!("client-spot-filled");
            execution["orderPrice"] = serde_json::json!("3930.41");
            execution["orderQty"] = serde_json::json!("0.010");
            execution["execPrice"] = serde_json::json!("3930.41");
            execution["execQty"] = serde_json::json!("0.010");
            execution["execTime"] = serde_json::json!(exec_ms.to_string());
            executions["result"]["list"] = serde_json::json!([execution]);
        }

        let mut active = empty.clone();
        active["result"]["list"] = serde_json::json!([realtime["result"]["list"][0]]);

        let router = Router::new()
            .route(
                "/v5/order/realtime",
                get(move || std::future::ready(Json(active.clone()))),
            )
            .route(
                "/v5/order/history",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    assert_eq!(params.get("category").map(String::as_str), Some("spot"));

                    let response = if params.contains_key("orderFilter") {
                        empty.clone()
                    } else if params.contains_key("orderStatus") {
                        terminal.clone()
                    } else {
                        ordinary.clone()
                    };

                    std::future::ready(Json(response))
                }),
            )
            .route(
                "/v5/execution/list",
                get(move || std::future::ready(Json(executions.clone()))),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (mut client, cache) = test_execution_client();
        client.config.product_types = vec![BybitProductType::Spot];
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        let spot: BybitInstrumentSpotResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_spot.json")).unwrap();
        let instrument = parse_spot_instrument(
            &spot.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let instrument_id = instrument.id();
        client.http_client.cache_instrument(instrument.clone());

        let account = AccountState::new(
            client.core.account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                Money::from("10000.0 USDT"),
                Money::from("0 USDT"),
                Money::from("10000.0 USDT"),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        cache.borrow_mut().add_instrument(instrument).unwrap();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(MarginAccount::new(account, true)))
            .unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
        engine.register_client(Box::new(client)).unwrap();
        let mass = engine
            .get_client(&BYBIT_CLIENT_ID)
            .unwrap()
            .generate_mass_status(None)
            .await
            .unwrap()
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        manager.reconcile_execution_mass_status(&mass, &RefCell::new(engine));
        server.abort();

        let complete = history_failure.is_none();
        let cache = cache.borrow();

        let mut orders = cache
            .orders(None, None, None, None, None)
            .iter()
            .map(|order| {
                (
                    order.client_order_id(),
                    order.venue_order_id(),
                    order.status(),
                    order.filled_qty(),
                    order.avg_px(),
                )
            })
            .collect::<Vec<_>>();

        orders.sort_by_key(|order| order.0);
        let mut expected_orders = vec![
            (
                ClientOrderId::from("client-open-1"),
                Some(VenueOrderId::from("open-order-1")),
                OrderStatus::Accepted,
                Quantity::from("0.00000"),
                None,
            ),
            (
                ClientOrderId::from("client-spot-filled"),
                Some(VenueOrderId::from("spot-filled")),
                OrderStatus::Filled,
                Quantity::from("0.01000"),
                Some(dec!(3930.41)),
            ),
        ];

        if history_failure == Some("capped") {
            expected_orders.insert(
                1,
                (
                    ClientOrderId::from("client-spot-canceled"),
                    Some(VenueOrderId::from("spot-canceled")),
                    OrderStatus::Canceled,
                    Quantity::from("0.00000"),
                    None,
                ),
            );
        }

        let trade_ids = cache
            .order(&ClientOrderId::from("client-spot-filled"))
            .unwrap()
            .trade_ids()
            .into_iter()
            .copied()
            .collect::<Vec<_>>();

        let positions = cache
            .positions(None, None, None, None, None)
            .iter()
            .map(|position| {
                (
                    position.instrument_id,
                    position.side,
                    position.quantity,
                    position.avg_px_open,
                )
            })
            .collect::<Vec<_>>();

        let expected_positions = if complete {
            vec![(
                instrument_id,
                PositionSide::Long,
                Quantity::from("0.01000"),
                dec!(3930.41),
            )]
        } else {
            vec![]
        };

        let cutoff_ms = if fill_reported { exec_ms } else { updated_ms };

        let expected_window = if complete {
            (None, true)
        } else {
            (
                Some(UnixNanos::from(cutoff_ms * NANOSECONDS_IN_MILLISECOND)),
                false,
            )
        };

        assert_eq!(positions, expected_positions);
        assert_eq!(orders, expected_orders);
        assert_eq!(trade_ids.len(), 1);
        assert_eq!(
            trade_ids[0] == TradeId::from("e0cbe81d-0f18-5866-9415-cf319b5dab3b"),
            fill_reported
        );
        assert_eq!(
            (mass.lookback_start(), mass.reports_complete()),
            expected_window
        );
    }

    #[rstest]
    #[case::in_scope(None, "BTCUSDT", false)]
    #[case::excluded(Some("ETHUSDT-LINEAR.BYBIT"), "BTCUSDT", true)]
    #[case::unknown_identity(Some("ETHUSDT-LINEAR.BYBIT"), "", false)]
    #[tokio::test]
    async fn test_position_reconciliation_scope(
        #[case] scope: Option<&str>,
        #[case] symbol: &str,
        #[case] succeeds: bool,
    ) {
        let mut response: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_positions.json"),
        )
        .unwrap();
        response["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        response["result"]["nextPageCursor"] = serde_json::json!("");
        response["result"]["list"][0]["symbol"] = serde_json::json!(symbol);
        let router = Router::new().route(
            "/v5/position/list",
            get(move || std::future::ready(Json(response.clone()))),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, _) = test_execution_client();
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        client.config.product_types = vec![BybitProductType::Spot, BybitProductType::Linear];
        client.config.load_ids = scope.map(|id| vec![InstrumentId::from(id)]);
        client.http_client.set_use_spot_position_reports(true);

        let command = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let inline = client.generate_position_status_reports(&command).await;
        let task = client
            .generate_position_status_reports_task(&command)
            .unwrap();

        tokio::spawn(task.collection).await.unwrap();
        let owned = (task.finish)();

        if succeeds {
            assert_eq!(inline.unwrap(), vec![]);
            assert_eq!(owned.unwrap(), vec![]);
        } else {
            let message = if symbol.is_empty() {
                "Position symbol is empty, category=Linear, symbol=None, settle_coin=Some(\"USDT\")"
            } else {
                "Instrument BTCUSDT-LINEAR not found in cache, ensure instruments loaded first"
            };

            assert_eq!(inline.unwrap_err().to_string(), message);
            assert_eq!(owned.unwrap_err().to_string(), message);
        }

        let error = client
            .http_client
            .request_position_status_reports(
                client.core.account_id,
                BybitProductType::Spot,
                Some(InstrumentId::from("BTCUSDT-SPOT.BYBIT")),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not found in cache"), "{error}");
        server.abort();
    }

    #[rstest]
    #[case::bounded_miss(Some(5), None, 1_672_282_722_429, false)]
    #[case::bounded_excluded(Some(5), Some("ETHUSDT-LINEAR.BYBIT"), 1_672_282_722_429, true)]
    #[case::before_window(Some(5), None, 1_672_282_722_428, true)]
    #[case::unbounded_miss(None, None, 1_672_282_722_429, false)]
    #[case::before_retention_limit(
        Some(1_439),
        Some("ETHUSDT-LINEAR.BYBIT"),
        1_672_282_722_429,
        true
    )]
    #[case::retention_limit(Some(1_440), Some("ETHUSDT-LINEAR.BYBIT"), 1_672_282_722_429, false)]
    #[case::after_retention_limit(
        Some(1_441),
        Some("ETHUSDT-LINEAR.BYBIT"),
        1_672_282_722_429,
        false
    )]
    #[case::two_days(Some(2_880), Some("ETHUSDT-LINEAR.BYBIT"), 1_672_282_722_429, false)]
    #[case::before_venue_limit(
        Some(10_079),
        Some("ETHUSDT-LINEAR.BYBIT"),
        1_672_282_722_429,
        false
    )]
    #[case::venue_limit(Some(10_080), Some("ETHUSDT-LINEAR.BYBIT"), 1_672_282_722_429, false)]
    #[case::venue_window(Some(10_081), Some("ETHUSDT-LINEAR.BYBIT"), 1_672_282_722_429, false)]
    #[tokio::test]
    async fn test_mass_status_historical_fill_completeness(
        #[case] lookback: Option<u64>,
        #[case] scope: Option<&str>,
        #[case] exec_ms: u64,
        #[case] complete: bool,
    ) {
        let mut fills: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        fills["result"]["list"].as_array_mut().unwrap().truncate(1);
        fills["result"]["list"][0]["symbol"] = serde_json::json!("UNLOADEDUSDT");
        fills["result"]["list"][0]["execTime"] = serde_json::json!(exec_ms.to_string());
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        let (mut client, _, server) = mass_status_client(fills, false, None, None).await;
        let cutoff = UnixNanos::from(1_672_282_722_429 * NANOSECONDS_IN_MILLISECOND);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            cutoff + DurationNanos::try_from_mins(lookback.unwrap_or(5)).unwrap(),
        )));
        client.config.load_ids = scope.map(|id| vec![InstrumentId::from(id)]);

        let result = client.generate_mass_status(lookback).await;

        let mass = result.unwrap().unwrap();
        assert_eq!(mass.lookback_start(), lookback.map(|_| cutoff));
        assert_eq!(mass.reports_complete(), lookback.is_none() || complete);
        assert_eq!(mass.order_reports().len(), 0);
        assert_eq!(mass.fill_reports().len(), 0);
        assert_eq!(mass.position_reports().len(), 0);

        server.abort();
    }

    #[rstest]
    #[case::all_base_coins_available("fills", true, None)]
    #[case::one_base_coin_unavailable("unavailable", false, None)]
    #[case::invalid_history_envelope("invalid_envelope", false, None)]
    #[case::invalid_time("invalid_time", false, None)]
    #[case::missing_time("missing_time", false, None)]
    #[case::empty_symbol_before_window("empty_symbol_before_window", true, None)]
    #[case::stalled_pages("stalled_pages", false, None)]
    #[case::conflicting_cache("conflicting_cache", false, None)]
    #[case::conflicting_snapshot("conflicting_snapshot", false, None)]
    #[case::conflicting_snapshot_no_fill("conflicting_snapshot_no_fill", false, None)]
    #[case::conflicting_siblings("conflicting_siblings", false, None)]
    #[case::conflicting_malformed_fill("conflicting_malformed_fill", false, None)]
    #[case::conflicting_decoded_fill("conflicting_decoded_fill", false, None)]
    #[case::conflicting_empty_symbol("conflicting_empty_symbol", false, None)]
    #[case::conflicting_missing_symbol("conflicting_missing_symbol", false, None)]
    #[case::conflicting_uncached_fill("conflicting_uncached_fill", false, None)]
    #[case::conflicting_fill_instrument("conflicting_fill_instrument", false, None)]
    #[case::conflicting_duplicate_execution("conflicting_duplicate_execution", false, None)]
    #[case::conflicting_working(
        "conflicting_working",
        false,
        Some("Conflicting identity for working Bybit option order")
    )]
    #[case::conflicting_merged_identity(
        "conflicting_merged_identity",
        false,
        Some("Conflicting identity for working Bybit option order")
    )]
    #[case::conflicting_order_history(
        "conflicting_order_history",
        false,
        Some("Conflicting identity for working Bybit option order")
    )]
    #[case::conflicting_history_instrument(
        "conflicting_history_instrument",
        false,
        Some("Conflicting identity for working Bybit option order")
    )]
    #[case::conflicting_history_only_instrument("conflicting_history_only_instrument", false, None)]
    #[case::conflicting_realtime_orders(
        "conflicting_realtime_orders",
        false,
        Some("Conflicting identity for working Bybit option order")
    )]
    #[case::compatible_order_history("compatible_order_history", true, None)]
    #[case::missing_proven_fills("missing_proven_fills", false, None)]
    #[case::inferred_fill_quantity("inferred_fill_quantity", false, None)]
    #[case::short_fill_quantity("short_fill_quantity", false, None)]
    #[case::overlapping_fill_quantity("overlapping_fill_quantity", false, None)]
    #[case::complementary_fill_quantity("complementary_fill_quantity", true, None)]
    #[case::missing_commission("missing_fee", false, Some("missing field `execFee`"))]
    #[case::invalid_commission("invalid_fee", false, Some("Failed to parse execFee"))]
    #[case::empty_symbol("empty_symbol", false, None)]
    #[case::empty_order_id("empty_order_id", false, None)]
    #[case::negative_time("negative_time", false, None)]
    #[case::blank_fee_currency("blank_currency", false, Some("execution.feeCurrency"))]
    #[case::padded_fee_currency("padded_currency", false, Some("execution.feeCurrency"))]
    #[case::uncached_invalid_commission("uncached_fee", false, Some("Failed to parse execFee"))]
    #[tokio::test]
    async fn test_bounded_mass_status_scopes_option_fills_by_base_coin(
        #[case] eth_history: &str,
        #[case] complete: bool,
        #[case] expected_error: Option<&str>,
    ) {
        use crate::{
            common::parse::parse_option_instrument, http::models::BybitInstrumentOptionResponse,
        };

        let mut definition: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_instruments_option.json")).unwrap();
        let eth: BybitInstrumentOptionResponse =
            serde_json::from_value(definition.clone()).unwrap();
        definition["result"]["list"][0]["symbol"] = serde_json::json!("BTC-26JUN26-100000-C");
        definition["result"]["list"][0]["baseCoin"] = serde_json::json!("BTC");
        definition["result"]["list"][0]["optionsType"] = serde_json::json!("Call");
        let btc: BybitInstrumentOptionResponse = serde_json::from_value(definition).unwrap();
        let cutoff = UnixNanos::from(1_672_282_722_429 * NANOSECONDS_IN_MILLISECOND);
        let now = cutoff + DurationNanos::try_from_mins(5).unwrap();
        let instrument = parse_option_instrument(&eth.result.list[0], now, now).unwrap();
        let btc_instrument = parse_option_instrument(&btc.result.list[0], now, now).unwrap();
        let btc_id = btc_instrument.id();
        let instrument_id = instrument.id();
        let venue_order_id = VenueOrderId::from("open-order-1");
        let mut fills: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_executions.json")).unwrap();
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        fills["result"]["category"] = serde_json::json!("option");
        fills["result"]["list"].as_array_mut().unwrap().truncate(1);
        let row = &mut fills["result"]["list"][0];
        row["symbol"] = serde_json::json!("ETH-26JUN26-16000-P");
        row["orderId"] = serde_json::json!(venue_order_id.as_str());
        row["orderLinkId"] = serde_json::json!("option-client");
        row["execQty"] = serde_json::json!("1");
        row["execPrice"] = serde_json::json!("45.0");
        let btc_order_id = VenueOrderId::from("btc-order-1");
        let mut btc_fills = fills.clone();
        btc_fills["result"]["list"][0]["symbol"] = serde_json::json!("BTC-26JUN26-100000-C");
        btc_fills["result"]["list"][0]["orderId"] = serde_json::json!(btc_order_id.as_str());
        btc_fills["result"]["list"][0]["orderLinkId"] = serde_json::json!("btc-client");
        btc_fills["result"]["list"][0]["execId"] = serde_json::json!("btc-execution-1");
        let mut empty = fills.clone();
        empty["result"]["list"] = serde_json::json!([]);
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&queries);

        let eth_fills = option_execution_history_response(eth_history, fills.clone());
        let (mut orders, mut order_history, positions) =
            option_execution_snapshots(eth_history, &empty, venue_order_id, btc_order_id);
        if eth_history == "conflicting_realtime_orders" {
            orders["result"]["list"]
                .as_array_mut()
                .unwrap()
                .append(order_history["result"]["list"].as_array_mut().unwrap());
        }

        let reconcile_position = !positions["result"]["list"].as_array().unwrap().is_empty();

        let router = Router::new()
            .route(
                "/v5/execution/list",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let coin = params.get("baseCoin").cloned();
                    let order_id = params.get("orderId").cloned();
                    let symbol = params.get("symbol").cloned();
                    let cursor = params.get("cursor").cloned();

                    let response = match coin.as_deref() {
                        Some("BTC") => btc_fills.clone(),
                        Some("ETH") => eth_fills.clone(),
                        _ if order_id.as_deref() == Some(venue_order_id.as_str()) => fills.clone(),
                        _ => empty.clone(),
                    };

                    captured
                        .lock()
                        .unwrap()
                        .push((coin, order_id, symbol, cursor));
                    std::future::ready(Json(response))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move || std::future::ready(Json(orders.clone()))),
            )
            .route(
                "/v5/order/history",
                get(move || std::future::ready(Json(order_history.clone()))),
            )
            .route(
                "/v5/position/list",
                get(move || std::future::ready(Json(positions.clone()))),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, cache) = test_execution_client();
        client.config.product_types = vec![BybitProductType::Option];
        client.config.load_ids = Some(vec![
            instrument_id,
            InstrumentId::from("ETH-26JUN26-16500-P-OPTION.BYBIT"),
            btc_id,
        ]);
        client.clock = Box::leak(Box::new(AtomicTime::new(false, now)));
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();

        if eth_history != "uncached_fee" {
            client.http_client.cache_instrument(instrument.clone());
        }

        client.http_client.cache_instrument(btc_instrument);

        let cached_eth_id = match eth_history {
            "conflicting_cache"
            | "conflicting_snapshot"
            | "conflicting_snapshot_no_fill"
            | "conflicting_working" => btc_id,
            _ => instrument_id,
        };

        for (id, client_id) in [
            (cached_eth_id, "option-client"),
            (btc_id, "btc-client"),
            (instrument_id, "other-option-client"),
        ] {
            let quantity =
                if eth_history == "inferred_fill_quantity" && client_id == "option-client" {
                    Quantity::from("3")
                } else {
                    Quantity::from("1")
                };

            let order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(ClientOrderId::from(client_id))
                .instrument_id(id)
                .side(OrderSide::Buy)
                .price(Price::from("45.0"))
                .quantity(quantity)
                .build();
            cache
                .borrow_mut()
                .add_order(order, None, None, false)
                .unwrap();
        }

        cache_option_fill_for_quantity_check(
            eth_history,
            &client,
            &cache,
            &instrument,
            venue_order_id,
        );
        let mass = client.generate_mass_status(Some(5)).await;
        if let Some(expected) = expected_error {
            let error = mass.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
            server.abort();
            return;
        }

        let mass = mass.unwrap().unwrap();
        assert_eq!(mass.lookback_start(), Some(cutoff));
        assert_eq!(mass.reports_complete(), complete);
        let reports = mass.fill_reports();
        let eth_fill_retained = complete
            || matches!(
                eth_history,
                "stalled_pages"
                    | "missing_time"
                    | "short_fill_quantity"
                    | "overlapping_fill_quantity"
            );
        assert_eq!(reports.len(), if eth_fill_retained { 2 } else { 1 });
        assert_eq!(
            mass.order_reports().len(),
            usize::from(matches!(
                eth_history,
                "stalled_pages"
                    | "conflicting_cache"
                    | "conflicting_siblings"
                    | "compatible_order_history"
                    | "missing_proven_fills"
                    | "inferred_fill_quantity"
                    | "short_fill_quantity"
                    | "overlapping_fill_quantity"
                    | "complementary_fill_quantity"
            )),
        );

        assert_option_order_history(eth_history, &mass, venue_order_id, cutoff);

        let positions = mass.position_reports();
        assert_eq!(positions.len(), usize::from(reconcile_position));

        if reconcile_position {
            let [position] = positions[&instrument_id].as_slice() else {
                panic!("Expected one ETH option position");
            };

            assert_eq!(position.quantity, Quantity::from("1"));
        }

        let [btc_fill] = reports[&btc_order_id].as_slice() else {
            panic!("Expected one BTC option fill");
        };

        assert_eq!(btc_fill.instrument_id, btc_id);
        assert_eq!(btc_fill.last_px, Price::from("45.0"));
        assert_eq!(btc_fill.last_qty, Quantity::from("1"));

        if eth_fill_retained {
            let [eth_fill] = reports[&venue_order_id].as_slice() else {
                panic!("Expected one ETH option fill");
            };

            assert_eq!(eth_fill.instrument_id, instrument_id);
            assert_eq!(eth_fill.last_px, Price::from("45.0"));
            assert_eq!(eth_fill.last_qty, Quantity::from("1"));
        }

        assert_targeted_option_fills(&client, now, instrument_id, btc_id, venue_order_id).await;

        let mut expected_queries = vec![
            (Some("BTC".to_string()), None, None, None),
            (Some("ETH".to_string()), None, None, None),
        ];

        if eth_history == "stalled_pages" {
            expected_queries.push((
                Some("ETH".to_string()),
                None,
                None,
                Some("repeated-eth".to_string()),
            ));
        }

        expected_queries.extend(
            [
                None,
                Some("ETH-26JUN26-16000-P"),
                Some("BTC-26JUN26-100000-C"),
            ]
            .into_iter()
            .map(|symbol| {
                (
                    None,
                    Some(venue_order_id.to_string()),
                    symbol.map(str::to_owned),
                    None,
                )
            }),
        );

        assert_eq!(*queries.lock().unwrap(), expected_queries);
        server.abort();
    }

    #[rstest]
    #[case::partial(1, 1)]
    #[case::full(2, 0)]
    fn test_cached_fill_coverage_excludes_voided_replays(
        #[case] voided: u64,
        #[case] remaining: u64,
    ) {
        use nautilus_model::events::order::spec::OrderFillVoidedSpec;

        let instrument = crypto_perpetual_ethusdt();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .quantity(Quantity::from(3))
            .price(Price::from("45.0"))
            .build();
        let account_id = AccountId::from("BYBIT-001");
        let venue_order_id = VenueOrderId::from("BYBIT-ORDER");
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        order.apply(accepted).unwrap();

        let trade_id = TradeId::from("2d89666b-1a1e-5a75-b193-4eb3b454c757");

        let OrderEventAny::Filled(mut fill) = TestOrderEventStubs::filled(
            &order,
            &instrument.into(),
            Some(trade_id),
            None,
            Some(Price::from("45.0")),
            Some(Quantity::from(2)),
            None,
            None,
            None,
            Some(account_id),
        ) else {
            unreachable!();
        };

        fill.reconciliation = true;
        let correction = OrderFillVoidedSpec::builder()
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .venue_order_id(fill.venue_order_id)
            .account_id(fill.account_id)
            .trade_id(fill.trade_id)
            .voided_qty(Quantity::from(voided))
            .order_side(fill.order_side)
            .order_type(fill.order_type)
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .maybe_position_id(fill.position_id)
            .build();
        order.apply(OrderEventAny::Filled(fill)).unwrap();
        order.apply(OrderEventAny::FillVoided(correction)).unwrap();
        let (trades, quantity) = cached_native_fill_coverage(&order);

        assert_eq!(order.filled_qty(), Quantity::from(remaining));
        assert_eq!(trades, vec![&trade_id]);
        assert_eq!(quantity, 0);
    }

    fn cache_option_fill_for_quantity_check(
        eth_history: &str,
        client: &BybitExecutionClient,
        cache: &RefCell<Cache>,
        instrument: &InstrumentAny,
        venue_order_id: VenueOrderId,
    ) {
        use nautilus_execution::reconciliation::create_inferred_reconciliation_trade_id;

        if !matches!(
            eth_history,
            "overlapping_fill_quantity" | "complementary_fill_quantity" | "inferred_fill_quantity"
        ) {
            return;
        }

        let account = client.core.account_id;
        let mut cache = cache.borrow_mut();
        let client_id = ClientOrderId::from("option-client");
        let order = cache.order(&client_id).unwrap().clone();
        let accepted = TestOrderEventStubs::accepted(&order, account, venue_order_id);
        cache.update_order(&accepted).unwrap();

        let order = cache.order(&client_id).unwrap().clone();
        let price = Price::from("45.0");
        let quantity = Quantity::from("1");
        let ts = UnixNanos::from(1_672_282_722_429 * NANOSECONDS_IN_MILLISECOND);
        let position_id = PositionId::from("P-BYBIT-OPTION");

        let trade_id = match eth_history {
            "overlapping_fill_quantity" => TradeId::from("e0cbe81d-0f18-5866-9415-cf319b5dab3b"),
            "inferred_fill_quantity" => create_inferred_reconciliation_trade_id(
                account,
                instrument.id(),
                client_id,
                Some(venue_order_id),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("2"),
                quantity,
                price,
                position_id,
                ts,
            ),
            _ => TradeId::from("known-only-to-cache"),
        };

        let OrderEventAny::Filled(mut fill) = TestOrderEventStubs::filled(
            &order,
            instrument,
            Some(trade_id),
            Some(position_id),
            Some(price),
            Some(quantity),
            None,
            None,
            Some(ts),
            Some(account),
        ) else {
            unreachable!();
        };

        fill.reconciliation = true;
        cache
            .update_order(&OrderEventAny::Filled(fill.clone()))
            .unwrap();

        if eth_history == "inferred_fill_quantity" {
            fill.trade_id = TradeId::from("native-after-inferred");
            fill.ts_event = UnixNanos::from(u64::from(ts) + NANOSECONDS_IN_MILLISECOND);
            cache.update_order(&OrderEventAny::Filled(fill)).unwrap();
        }
    }

    fn assert_option_order_history(
        eth_history: &str,
        mass: &ExecutionMassStatus,
        order_id: VenueOrderId,
        cutoff: UnixNanos,
    ) {
        match eth_history {
            "compatible_order_history" => {
                let order = &mass.order_reports()[&order_id];
                let client_id = Some(ClientOrderId::from("option-client"));
                assert_eq!(order.order_status, OrderStatus::PartiallyFilled);
                assert_eq!(order.client_order_id, client_id);
                assert_eq!(order.order_side, Some(OrderSide::Buy));
                assert_eq!(mass.fill_reports()[&order_id][0].client_order_id, client_id);
            }
            "missing_proven_fills"
            | "inferred_fill_quantity"
            | "short_fill_quantity"
            | "overlapping_fill_quantity"
            | "complementary_fill_quantity" => {
                let order = &mass.order_reports()[&order_id];
                assert_eq!(order.order_status, OrderStatus::PartiallyFilled);
                assert_eq!(order.ts_accepted, cutoff);

                let expected = if eth_history == "missing_proven_fills" {
                    "1"
                } else {
                    "2"
                };

                assert_eq!(order.filled_qty, Quantity::from(expected));
            }
            _ => {}
        }
    }

    fn option_execution_history_response(
        eth_history: &str,
        fills: serde_json::Value,
    ) -> serde_json::Value {
        let mut eth_fills = fills;

        match eth_history {
            "fills"
            | "conflicting_cache"
            | "conflicting_snapshot"
            | "conflicting_working"
            | "conflicting_order_history"
            | "conflicting_history_instrument"
            | "conflicting_history_only_instrument"
            | "conflicting_realtime_orders"
            | "short_fill_quantity"
            | "overlapping_fill_quantity"
            | "complementary_fill_quantity" => {}
            "compatible_order_history" => {
                eth_fills["result"]["list"][0]["orderLinkId"] = serde_json::json!("");
            }
            "invalid_envelope" => eth_fills["result"]["list"] = serde_json::Value::Null,
            "missing_proven_fills" | "inferred_fill_quantity" => {
                eth_fills["result"]["list"] = serde_json::json!([]);
            }
            "conflicting_merged_identity" => {
                let row = &mut eth_fills["result"]["list"][0];
                row["orderLinkId"] = serde_json::json!("");
                row["side"] = serde_json::json!("Sell");
            }
            "unavailable" | "conflicting_snapshot_no_fill" => {
                eth_fills["retCode"] = serde_json::json!(10001);
                eth_fills["retMsg"] = serde_json::json!("ETH execution history unavailable");
            }
            "invalid_time" => {
                eth_fills["result"]["list"][0]["execTime"] = serde_json::json!("invalid");
            }
            "missing_time" => {
                let rows = eth_fills["result"]["list"].as_array_mut().unwrap();
                let mut malformed = rows[0].clone();
                malformed["execId"] = serde_json::json!("malformed-eth-execution");
                malformed.as_object_mut().unwrap().remove("execTime");
                rows.push(malformed);
            }
            "empty_symbol_before_window" => {
                let rows = eth_fills["result"]["list"].as_array_mut().unwrap();
                let mut old = rows[0].clone();
                old["symbol"] = serde_json::json!("");
                old["execTime"] = serde_json::json!("1672282722428");
                old["execFee"] = serde_json::json!("invalid");
                rows.push(old);
            }
            "conflicting_siblings"
            | "conflicting_malformed_fill"
            | "conflicting_decoded_fill"
            | "conflicting_empty_symbol"
            | "conflicting_missing_symbol"
            | "conflicting_uncached_fill"
            | "conflicting_fill_instrument"
            | "conflicting_duplicate_execution" => {
                let rows = eth_fills["result"]["list"].as_array_mut().unwrap();
                let mut sibling = rows[0].clone();
                if eth_history != "conflicting_duplicate_execution" {
                    sibling["execId"] = serde_json::json!("second-eth-execution");
                }

                match eth_history {
                    "conflicting_malformed_fill" => {
                        sibling.as_object_mut().unwrap().remove("execTime");
                    }
                    "conflicting_decoded_fill" => {
                        sibling["execTime"] = serde_json::json!("invalid");
                    }
                    "conflicting_empty_symbol" => sibling["symbol"] = serde_json::json!(""),
                    "conflicting_missing_symbol" => {
                        sibling.as_object_mut().unwrap().remove("symbol");
                    }
                    "conflicting_uncached_fill" => {
                        sibling["symbol"] = serde_json::json!("ETH-26JUN26-16500-P");
                    }
                    "conflicting_fill_instrument" => {
                        sibling["symbol"] = serde_json::json!("ETH-26JUN26-17000-P");
                    }
                    _ => {}
                }

                sibling["orderLinkId"] = serde_json::json!("other-option-client");
                rows.push(sibling);
            }
            "stalled_pages" => {
                eth_fills["result"]["nextPageCursor"] = serde_json::json!("repeated-eth");
            }
            "negative_time" => {
                eth_fills["result"]["list"][0]["execTime"] = serde_json::json!("-1");
            }
            "empty_symbol" => {
                eth_fills["result"]["list"][0]["symbol"] = serde_json::json!("");
            }
            "empty_order_id" => {
                eth_fills["result"]["list"][0]["orderId"] = serde_json::json!("");
            }
            "blank_currency" => {
                eth_fills["result"]["list"][0]["feeCurrency"] = serde_json::json!("");
            }
            "padded_currency" => {
                eth_fills["result"]["list"][0]["feeCurrency"] = serde_json::json!("USDT ");
            }
            "uncached_fee" => {
                eth_fills["result"]["list"][0]["execFee"] = serde_json::json!("invalid");
            }
            "missing_fee" => {
                eth_fills["result"]["list"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("execFee");
            }
            "invalid_fee" => {
                let row = &mut eth_fills["result"]["list"][0];
                row["execFee"] = serde_json::json!("invalid");
                row["execTime"] = serde_json::json!("invalid");
            }
            _ => panic!("Unexpected history response case: {eth_history}"),
        }

        eth_fills
    }

    fn option_execution_snapshots(
        eth_history: &str,
        empty: &serde_json::Value,
        venue_order_id: VenueOrderId,
        btc_order_id: VenueOrderId,
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        let mut positions = empty.clone();
        let mut orders = empty.clone();
        let mut order_history = empty.clone();
        if !(eth_history == "stalled_pages"
            || eth_history.starts_with("conflicting_")
            || matches!(
                eth_history,
                "compatible_order_history"
                    | "missing_proven_fills"
                    | "inferred_fill_quantity"
                    | "short_fill_quantity"
                    | "overlapping_fill_quantity"
                    | "complementary_fill_quantity"
            ))
        {
            return (orders, order_history, positions);
        }

        let mut row: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_positions.json")).unwrap();
        let position = &mut row["result"]["list"][0];
        position["symbol"] = serde_json::json!("ETH-26JUN26-16000-P");
        position["size"] = serde_json::json!("1");
        position["avgPrice"] = serde_json::json!("45.0");
        positions["result"]["list"] = serde_json::json!([position]);

        let mut row: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let order = &mut row["result"]["list"][0];

        let (symbol, order_id, client_id) =
            if matches!(eth_history, "conflicting_cache" | "conflicting_siblings") {
                ("BTC-26JUN26-100000-C", btc_order_id, "btc-client")
            } else {
                ("ETH-26JUN26-16000-P", venue_order_id, "option-client")
            };

        order["symbol"] = serde_json::json!(symbol);
        order["orderId"] = serde_json::json!(order_id.as_str());
        order["orderLinkId"] = serde_json::json!(client_id);
        order["price"] = serde_json::json!("45.0");
        order["qty"] = serde_json::json!("1");
        order["leavesQty"] = serde_json::json!("0");
        order["cumExecQty"] = serde_json::json!("1");
        order["avgPrice"] = serde_json::json!("45.0");
        order["orderStatus"] = serde_json::json!("Filled");
        if matches!(
            eth_history,
            "conflicting_working"
                | "conflicting_merged_identity"
                | "conflicting_order_history"
                | "conflicting_history_instrument"
                | "conflicting_realtime_orders"
                | "compatible_order_history"
                | "missing_proven_fills"
                | "inferred_fill_quantity"
                | "short_fill_quantity"
                | "overlapping_fill_quantity"
                | "complementary_fill_quantity"
        ) {
            order["createdTime"] = serde_json::json!("1672282722429");
            order["qty"] = serde_json::json!("2");
            order["leavesQty"] = serde_json::json!("1");
            order["orderStatus"] = serde_json::json!("PartiallyFilled");
        }

        if eth_history == "conflicting_merged_identity" {
            order["side"] = serde_json::json!("");
        }

        if matches!(
            eth_history,
            "conflicting_order_history"
                | "conflicting_history_instrument"
                | "conflicting_realtime_orders"
                | "compatible_order_history"
        ) {
            let mut historical = order.clone();
            historical["updatedTime"] = serde_json::json!("1672282722429");
            historical["orderStatus"] = serde_json::json!("Cancelled");

            match eth_history {
                "compatible_order_history" => {
                    order["orderLinkId"] = serde_json::json!("");
                }
                "conflicting_history_instrument" => {
                    historical["symbol"] = serde_json::json!("ETH-26JUN26-17000-P");
                }
                _ => historical["orderLinkId"] = serde_json::json!("other-option-client"),
            }

            order_history["result"]["list"] = serde_json::json!([historical]);
        }

        if matches!(
            eth_history,
            "short_fill_quantity"
                | "overlapping_fill_quantity"
                | "complementary_fill_quantity"
                | "inferred_fill_quantity"
        ) {
            order["qty"] = serde_json::json!("3");
            order["cumExecQty"] = serde_json::json!("2");
        }

        if eth_history == "conflicting_history_only_instrument" {
            order["symbol"] = serde_json::json!("ETH-26JUN26-17000-P");
            order["updatedTime"] = serde_json::json!("1672282722429");
            order_history["result"]["list"] = serde_json::json!([order]);
        } else {
            orders["result"]["list"] = serde_json::json!([order]);
        }

        (orders, order_history, positions)
    }

    async fn assert_targeted_option_fills(
        client: &BybitExecutionClient,
        now: UnixNanos,
        instrument_id: InstrumentId,
        btc_id: InstrumentId,
        venue_order_id: VenueOrderId,
    ) {
        for target in [None, Some(instrument_id), Some(btc_id)] {
            let command = GenerateFillReports::new(
                UUID4::new(),
                now,
                target,
                Some(venue_order_id),
                None,
                None,
                None,
                None,
                None,
            );

            let order_fills = client.generate_fill_reports(command).await.unwrap();

            if target == Some(btc_id) {
                assert!(order_fills.is_empty());
                continue;
            }

            let [fill] = order_fills.as_slice() else {
                panic!("Expected one matching order fill");
            };

            assert_eq!(
                fill.trade_id,
                TradeId::from("e0cbe81d-0f18-5866-9415-cf319b5dab3b")
            );
            assert_eq!(fill.venue_order_id, venue_order_id);
            assert_eq!(fill.instrument_id, instrument_id);
        }
    }

    #[rstest]
    #[case::linear(BybitProductType::Linear, None, true)]
    #[case::all_options(BybitProductType::Option, None, false)]
    #[case::eth_option(
        BybitProductType::Option,
        Some("ETH-26JUN26-16000-P-OPTION.BYBIT"),
        true
    )]
    #[case::btc_option(
        BybitProductType::Option,
        Some("BTC-26JUN26-100000-C-OPTION.BYBIT"),
        true
    )]
    #[tokio::test]
    async fn test_mass_status_option_history_completeness(
        #[case] product_type: BybitProductType,
        #[case] scope: Option<&str>,
        #[case] complete: bool,
    ) {
        let mut fills: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        fills["result"]["list"] = serde_json::json!([]);
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        let (mut client, _, server) = mass_status_client(fills, false, None, None).await;
        let cutoff = UnixNanos::from(1_672_282_722_429 * NANOSECONDS_IN_MILLISECOND);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            cutoff + DurationNanos::try_from_mins(5).unwrap(),
        )));
        client.config.product_types = vec![product_type];
        client.config.load_ids = scope.map(|id| vec![InstrumentId::from(id)]);
        client.config.validate().unwrap();

        let mass = client.generate_mass_status(Some(5)).await.unwrap().unwrap();

        assert_eq!(mass.lookback_start(), Some(cutoff));
        assert_eq!(mass.reports_complete(), complete);
        assert_eq!(mass.order_reports().len(), 0);
        assert_eq!(mass.fill_reports().len(), 0);
        assert_eq!(mass.position_reports().len(), 0);
        server.abort();
    }

    #[rstest]
    #[case::missing("missing", false)]
    #[case::report("report", true)]
    #[case::cached_client("cached_client", true)]
    #[case::cached_venue("cached_venue", true)]
    #[tokio::test]
    async fn test_bounded_mass_status_fill_order_linkage(
        #[case] evidence: &str,
        #[case] complete: bool,
    ) {
        let mut fills: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        fills["result"]["list"].as_array_mut().unwrap().truncate(1);
        fills["result"]["list"][0]["symbol"] = serde_json::json!("ETHUSDT");
        fills["result"]["list"][0]["orderId"] = serde_json::json!("open-order-1");
        fills["result"]["list"][0]["orderLinkId"] = serde_json::json!("fill-client");

        let orders = (evidence == "report").then(|| {
            let mut orders: serde_json::Value = serde_json::from_str(
                &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
            )
            .unwrap();
            orders["result"]["list"].as_array_mut().unwrap().truncate(1);
            orders
        });

        let (mut client, cache, server) = mass_status_client(fills, false, orders, None).await;
        let cutoff = UnixNanos::from(1_672_282_722_429 * NANOSECONDS_IN_MILLISECOND);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            cutoff + DurationNanos::try_from_mins(5).unwrap(),
        )));

        if evidence.starts_with("cached_") {
            let client_order_id = ClientOrderId::from(if evidence == "cached_client" {
                "fill-client"
            } else {
                "cached-client"
            });

            let order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(client_order_id)
                .instrument_id(InstrumentId::from("ETHUSDT-LINEAR.BYBIT"))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.100"))
                .price(Price::from("50000.00"))
                .build();
            cache
                .borrow_mut()
                .add_order(order, None, None, false)
                .unwrap();

            if evidence == "cached_venue" {
                cache
                    .borrow_mut()
                    .add_venue_order_id(
                        &client_order_id,
                        &VenueOrderId::from("open-order-1"),
                        false,
                    )
                    .unwrap();
            }
        }

        let mass = client.generate_mass_status(Some(5)).await.unwrap().unwrap();

        assert_eq!(mass.lookback_start(), Some(cutoff));
        assert_eq!(mass.reports_complete(), complete);
        assert_eq!(
            mass.order_reports().len(),
            usize::from(evidence == "report")
        );
        let reports = mass.fill_reports();
        assert_eq!(reports.len(), 1);
        let fills = reports.get(&VenueOrderId::from("open-order-1")).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(
            fills[0].client_order_id,
            Some(ClientOrderId::from("fill-client"))
        );
        assert_eq!(fills[0].last_qty, Quantity::from("0.100"));
        assert_eq!(mass.position_reports().len(), 0);
        server.abort();
    }

    #[rstest]
    #[case::order_parse(
        true,
        "Failed to parse order.qty='not-a-number' as Decimal: Invalid decimal: unknown character"
    )]
    #[case::commission(
        false,
        "Failed to create commission from execFee='9999999999999999999999999999'"
    )]
    #[tokio::test]
    async fn test_bounded_mass_status_parse_failures(
        #[case] order_failure: bool,
        #[case] message: &str,
    ) {
        let mut fills: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        fills["result"]["list"].as_array_mut().unwrap().truncate(1);
        fills["result"]["list"][0]["symbol"] = serde_json::json!("ETHUSDT");
        fills["result"]["list"][0]["execFee"] = serde_json::json!("9999999999999999999999999999");
        let cutoff = UnixNanos::from(1_672_282_722_429 * NANOSECONDS_IN_MILLISECOND);

        let orders = if order_failure {
            fills["result"]["list"] = serde_json::json!([]);
            let mut orders: serde_json::Value = serde_json::from_str(
                &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
            )
            .unwrap();
            orders["result"]["list"].as_array_mut().unwrap().truncate(1);
            orders["result"]["list"][0]["qty"] = serde_json::json!("not-a-number");
            Some(orders)
        } else {
            None
        };

        let (mut client, _, server) = mass_status_client(fills, false, orders, None).await;
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            cutoff + DurationNanos::try_from_mins(5).unwrap(),
        )));

        let error = client.generate_mass_status(Some(5)).await.unwrap_err();

        assert_eq!(error.to_string(), message);
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_bounded_mass_status_retains_old_open_order() {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        let mut fills: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        fills["result"]["list"] = serde_json::json!([]);
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        let (mut client, cache, server) =
            mass_status_client(fills, false, Some(orders), None).await;
        let cutoff = UnixNanos::from(1_761_356_000_000 * NANOSECONDS_IN_MILLISECOND);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            cutoff + DurationNanos::try_from_mins(5).unwrap(),
        )));
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let client_order_id = ClientOrderId::from("client-open-1");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("3930.41"))
            .build();
        let strategy_id = order.strategy_id();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let mass = client.generate_mass_status(Some(5)).await.unwrap().unwrap();

        assert_eq!(mass.lookback_start(), Some(cutoff));
        assert!(mass.reports_complete());
        let reports = mass.order_reports();
        assert_eq!(reports.len(), 1);
        let report = reports.get(&VenueOrderId::from("open-order-1")).unwrap();
        assert_eq!(
            (report.instrument_id, report.order_status, report.ts_last),
            (
                instrument_id,
                OrderStatus::Accepted,
                UnixNanos::from(1_761_355_905_606 * NANOSECONDS_IN_MILLISECOND)
            )
        );
        let identity = client
            .dispatch_state
            .order_identities
            .get(&client_order_id)
            .unwrap();
        assert_eq!(
            (
                identity.instrument_id,
                identity.strategy_id,
                identity.order_side,
                identity.order_type,
                identity.venue_position_id
            ),
            (
                instrument_id,
                strategy_id,
                OrderSide::Buy,
                OrderType::Limit,
                None
            )
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_bulk_report_parse_failure_returns_error() {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"][0]["qty"] = serde_json::json!("not-a-number");
        let (client, _, server) = order_report_client(orders).await;

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        for fused in [false, true] {
            let error = if fused {
                client
                    .generate_order_status_reports(&command)
                    .await
                    .unwrap_err()
            } else {
                let task = client.generate_order_status_reports_task(&command).unwrap();
                tokio::spawn(task.collection).await.unwrap();
                (task.finish)().unwrap_err()
            };

            assert!(
                error
                    .to_string()
                    .contains("Failed to parse order.qty='not-a-number' as Decimal"),
                "error was: {error}",
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn test_bulk_report_keeps_orders_at_terminal_history_cap() {
        let mut realtime: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        realtime["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        let mut terminal = realtime["result"]["list"][0].clone();
        terminal["orderId"] = serde_json::json!("terminal-order");
        terminal["orderLinkId"] = serde_json::json!("client-terminal-order");
        terminal["orderStatus"] = serde_json::json!("Cancelled");
        let mut empty = realtime.clone();
        empty["result"]["list"] = serde_json::json!([]);

        let history = get(move |Query(params): Query<AHashMap<String, String>>| {
            let mut page = empty.clone();

            if params.get("settleCoin").is_some_and(|coin| coin == "USDT")
                && !params.contains_key("orderFilter")
                && let Some(status) = params.get("orderStatus")
            {
                assert_eq!(status, "Cancelled,Rejected,Deactivated");
                assert_eq!(params.get("limit").map(String::as_str), Some("50"));
                let offset = params
                    .get("cursor")
                    .map_or(0, |cursor| cursor.parse::<usize>().unwrap());
                let next = offset + 50;
                page["result"]["list"] = serde_json::json!(vec![terminal.clone(); 50]);
                page["result"]["nextPageCursor"] = serde_json::json!(if next == 10_000 {
                    String::new()
                } else {
                    next.to_string()
                });
            }

            std::future::ready(Json(page))
        });

        let (client, _, server) = order_report_client_with_history(
            realtime,
            Router::new(),
            history,
            BybitEnvironment::Mainnet,
        )
        .await;
        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .open_only(false)
            .build()
            .unwrap();

        let reports = client
            .generate_order_status_reports(&command)
            .await
            .unwrap();
        let error = client
            .http_client
            .request_order_status_reports(
                client.core.account_id,
                BybitProductType::Linear,
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        let mut results = reports
            .into_iter()
            .map(|report| (report.venue_order_id, report.order_status))
            .collect::<Vec<_>>();
        results.sort_by_key(|(id, _)| *id);

        assert_eq!(
            results,
            [
                (VenueOrderId::from("open-order-1"), OrderStatus::Accepted),
                (VenueOrderId::from("terminal-order"), OrderStatus::Canceled),
            ]
        );
        assert_eq!(
            error.to_string(),
            "Bybit terminal order history reached the 10000-order cap"
        );
        server.abort();
    }

    #[rstest]
    #[case::unbounded(None, None)]
    #[case::after_first(Some(1_761_355_905_607), None)]
    #[case::before_second(None, Some(1_761_355_905_608))]
    #[case::inclusive_bounds(Some(1_761_355_905_606), Some(1_761_355_905_606))]
    #[tokio::test]
    async fn test_bulk_report_keeps_working_orders_outside_window(
        #[case] start_ms: Option<u64>,
        #[case] end_ms: Option<u64>,
        #[values(false, true)] open_only: bool,
    ) {
        let orders = serde_json::from_str(&crate::common::testing::load_test_json(
            "http_get_orders_realtime.json",
        ))
        .unwrap();
        assert_bulk_report_ids(
            orders,
            open_only,
            start_ms.map(|ms| UnixNanos::from(ms * NANOSECONDS_IN_MILLISECOND)),
            end_ms.map(|ms| UnixNanos::from(ms * NANOSECONDS_IN_MILLISECOND)),
            vec!["open-order-1", "open-order-2"],
        )
        .await;
    }

    #[rstest]
    #[case::matching("3930.41", "0.002", true)]
    #[case::price_changed("4000.00", "0.002", false)]
    #[case::filled_qty_differs("3930.41", "0.001", false)]
    #[tokio::test]
    async fn test_bulk_report_checks_old_order_against_cache_at_finalization(
        #[case] cached_price: Price,
        #[case] cached_filled_qty: Quantity,
        #[case] retains_report: bool,
        #[values(false, true)] has_client_order_id: bool,
    ) {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        orders["result"]["list"][0]["orderStatus"] = serde_json::json!("PartiallyFilled");
        orders["result"]["list"][0]["cumExecQty"] = serde_json::json!("0.002");
        if !has_client_order_id {
            orders["result"]["list"][0]["orderLinkId"] = serde_json::json!("");
        }

        let (client, cache, server) = order_report_client(orders).await;
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let client_order_id = ClientOrderId::from("client-open-1");
        let venue_order_id = VenueOrderId::from("open-order-1");
        let cutoff = UnixNanos::from(1_761_355_905_606 * NANOSECONDS_IN_MILLISECOND + 1);

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            cutoff,
            true,
            Some(instrument_id),
            Some(cutoff),
            None,
            None,
            None,
            None,
        );

        let task = client.generate_order_status_reports_task(&command).unwrap();
        tokio::spawn(task.collection).await.unwrap();

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(cached_price)
            .build();
        let accepted =
            TestOrderEventStubs::accepted(&order, client.core.account_id, venue_order_id);
        order.apply(accepted).unwrap();
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = instrument_id;
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument.into(),
            None,
            None,
            Some(Price::from("3930.41")),
            Some(cached_filled_qty),
            None,
            None,
            None,
            Some(client.core.account_id),
        );
        order.apply(fill).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let reports = (task.finish)().unwrap();

        let reported_ids: Vec<_> = reports.iter().map(|report| report.venue_order_id).collect();

        let expected_ids = if retains_report {
            vec![venue_order_id]
        } else {
            vec![]
        };

        assert_eq!(reported_ids, expected_ids);
        assert!(
            !client
                .dispatch_state
                .order_snapshots
                .contains_key(&client_order_id)
        );
        server.abort();
    }

    const CANCELED_MS: u64 = 1_761_355_905_610;
    const CANCELED_NS: u64 = CANCELED_MS * NANOSECONDS_IN_MILLISECOND;

    #[rstest]
    #[case::unbounded(None, None, vec!["open-order-1", "open-order-2"])]
    #[case::inside(Some(CANCELED_NS - 1), Some(CANCELED_NS + 1), vec!["open-order-1", "open-order-2"])]
    #[case::inclusive(Some(CANCELED_NS), Some(CANCELED_NS), vec!["open-order-1", "open-order-2"])]
    #[case::after_cancel(Some(CANCELED_NS + 1), None, vec!["open-order-1"])]
    #[case::before_cancel(None, Some(CANCELED_NS - 1), vec!["open-order-1"])]
    #[tokio::test]
    async fn test_bulk_report_window_filters_only_closed_orders(
        #[case] start: Option<u64>,
        #[case] end: Option<u64>,
        #[case] expected: Vec<&str>,
        #[values(false, true)] open_only: bool,
    ) {
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        let canceled = &mut orders["result"]["list"][1];
        canceled["orderStatus"] = serde_json::json!("Cancelled");
        canceled["updatedTime"] = serde_json::json!(CANCELED_MS.to_string());
        assert_bulk_report_ids(
            orders,
            open_only,
            start.map(UnixNanos::from),
            end.map(UnixNanos::from),
            expected,
        )
        .await;
    }

    async fn assert_bulk_report_ids(
        orders: serde_json::Value,
        open_only: bool,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        expected: Vec<&str>,
    ) {
        let (client, _, server) = order_report_client(orders).await;

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            open_only,
            Some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
            start,
            end,
            None,
            None,
            None,
        );
        let task = client.generate_order_status_reports_task(&command).unwrap();
        tokio::spawn(task.collection).await.unwrap();

        let collected = (task.finish)().unwrap();
        let fused = client
            .generate_order_status_reports(&command)
            .await
            .unwrap();

        let expected: Vec<_> = expected.into_iter().map(VenueOrderId::from).collect();
        assert_eq!(
            collected
                .iter()
                .map(|report| report.venue_order_id)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            fused
                .iter()
                .map(|report| report.venue_order_id)
                .collect::<Vec<_>>(),
            expected
        );
        server.abort();
    }

    async fn order_report_client(
        response: serde_json::Value,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        order_report_client_with_routes(response, Router::new()).await
    }

    async fn order_report_client_with_routes(
        response: serde_json::Value,
        router: Router,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        let history = response.clone();
        order_report_client_with_history(
            response,
            router,
            get(move || std::future::ready(Json(history.clone()))),
            BybitEnvironment::Mainnet,
        )
        .await
    }

    async fn order_report_client_with_history(
        response: serde_json::Value,
        router: Router,
        history: MethodRouter,
        environment: BybitEnvironment,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        let router = router
            .route(
                "/v5/order/realtime",
                get(move || std::future::ready(Json(response.clone()))),
            )
            .route("/v5/order/history", history);
        execution_client_with_order_routes(router, environment).await
    }

    async fn execution_client_with_order_routes(
        router: Router,
        environment: BybitEnvironment,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let config = BybitExecutionClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            environment,
            base_url_http: Some(format!("http://{addr}")),
            http_timeout_secs: 15,
            max_retries: 0,
            retry_delay_initial_ms: 10,
            retry_delay_max_ms: 10,
            ..Default::default()
        };

        let (client, cache) = test_execution_client_with_config(config);
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        client.http_client.cache_instrument(instrument.into());
        (client, cache, server)
    }

    #[rstest]
    #[tokio::test]
    async fn test_bulk_report_finalization_emits_fill_before_status_result() {
        let client_order_id = ClientOrderId::from("O-FAST-DRAIN");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let mut report =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Filled, None);
        report.filled_qty = Quantity::from("0.5");
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["nextPageCursor"] = serde_json::json!("");
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        orders["result"]["list"][0]["orderStatus"] = serde_json::json!("Filled");
        orders["result"]["list"][0]["orderId"] = serde_json::json!(report.venue_order_id.as_str());
        orders["result"]["list"][0]["orderLinkId"] = serde_json::json!(client_order_id.as_str());
        orders["result"]["list"][0]["cumExecQty"] = serde_json::json!("0.5");
        let (mut client, _cache, server) = order_report_client(orders).await;
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let mut instruments = AHashMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        client.http_client.instruments_cache.store(instruments);
        client.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("S-001"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                venue_position_id: None,
            },
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        cache_fee_rates(&client, instrument_id);
        let json = crate::common::testing::load_test_json("ws_account_execution_fast.json");
        let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
            serde_json::from_str(&json).unwrap();
        fast.data[0].category = BybitProductType::Linear;
        fast.data[0].symbol = Ustr::from("ETHUSDT");
        fast.data[0].order_id = report.venue_order_id.as_str().into();
        fast.data[0].order_link_id = Ustr::from("");
        fast.data[0].exec_price = "3000.00".to_string();
        fast.data[0].exec_qty = "0.5".to_string();
        dispatch_ws_message(
            &crate::websocket::messages::BybitWsMessage::AccountExecutionFast(fast),
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
        assert!(rx.try_recv().is_err());

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        );

        let task = client.generate_order_status_reports_task(&command).unwrap();
        task.collection.await;
        let reports = (task.finish)().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].filled_qty, Quantity::from("0.5"));
        assert_eq!(reports[0].venue_order_id, report.venue_order_id);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                assert_eq!(fill.last_qty, Quantity::from("0.5"));
                assert_eq!(
                    fill.trade_id.as_str(),
                    "3510f361-0add-5c7b-a2e7-9679810944fc"
                );
            }
            other => panic!("Expected FillReport after finalization, found {other:?}"),
        }

        assert!(rx.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case::pending(true, false)]
    #[case::late_closed(false, false)]
    #[case::stale_open_after_cleanup(false, true)]
    #[tokio::test]
    async fn test_query_order_restores_pending_fill_without_recreating_completed_state(
        #[case] recover_pending: bool,
        #[case] stale_open: bool,
    ) {
        let client_order_id = ClientOrderId::from("O-FAST-DRAIN");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let mut report =
            sample_order_status_report(client_order_id, instrument_id, OrderStatus::Filled, None);
        report.filled_qty = Quantity::from("0.5");
        let mut orders: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_orders_realtime.json"),
        )
        .unwrap();
        orders["result"]["nextPageCursor"] = serde_json::json!("");
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);

        let status = if stale_open { "New" } else { "Filled" };
        orders["result"]["list"][0]["orderStatus"] = serde_json::json!(status);
        orders["result"]["list"][0]["orderId"] = serde_json::json!(report.venue_order_id.as_str());
        orders["result"]["list"][0]["orderLinkId"] = serde_json::json!(client_order_id.as_str());

        let filled_qty = if stale_open { "0" } else { "0.5" };
        orders["result"]["list"][0]["cumExecQty"] = serde_json::json!(filled_qty);
        let (mut client, _cache, server) = order_report_client(orders).await;
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let json = crate::common::testing::load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = parse_linear_instrument(
            &response.result.list[1],
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();
        let mut instruments = AHashMap::new();
        instruments.insert(instrument_id.symbol.inner(), instrument);
        client.http_client.instruments_cache.store(instruments);
        if recover_pending || stale_open {
            client.dispatch_state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    instrument_id,
                    strategy_id: StrategyId::from("S-001"),
                    order_side: OrderSide::Buy,
                    order_type: OrderType::Limit,
                    venue_position_id: None,
                },
            );
        }

        if stale_open {
            client
                .dispatch_state
                .cleanup_rejected_order(client_order_id);
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        if recover_pending {
            cache_fee_rates(&client, instrument_id);
            let json = crate::common::testing::load_test_json("ws_account_execution_fast.json");
            let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
                serde_json::from_str(&json).unwrap();
            fast.data[0].category = BybitProductType::Linear;
            fast.data[0].symbol = Ustr::from("ETHUSDT");
            fast.data[0].order_id = report.venue_order_id.as_str().into();
            fast.data[0].order_link_id = Ustr::from("");
            fast.data[0].exec_price = "3000.00".to_string();
            fast.data[0].exec_qty = "0.5".to_string();
            dispatch_ws_message(
                &crate::websocket::messages::BybitWsMessage::AccountExecutionFast(fast),
                client.core.account_id,
                &client.http_client.instruments_cache.load(),
                client.clock,
                &client.dispatch_state,
                &client.emitter,
            );
        }

        assert!(rx.try_recv().is_err());

        client
            .query_order(QueryOrder::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                client_order_id,
                Some(report.venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        if recover_pending {
            assert!(matches!(
                rx.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Accepted(_))
            ));
            assert!(matches!(
                rx.try_recv().unwrap(),
                ExecutionEvent::Report(ExecutionReport::Fill(_))
            ));
        }

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::Order(reconciled)) = event else {
            panic!("expected order report, found {event:?}");
        };

        let expected_status = if stale_open {
            OrderStatus::Accepted
        } else {
            OrderStatus::Filled
        };

        assert_eq!(reconciled.client_order_id, Some(client_order_id));
        assert_eq!(reconciled.venue_order_id, report.venue_order_id);
        assert_eq!(reconciled.order_status, expected_status);
        assert!(rx.try_recv().is_err());

        if !recover_pending {
            assert!(client.dispatch_state.order_identities.is_empty());
            assert!(client.dispatch_state.order_venue_ids.is_empty());
            assert!(client.dispatch_state.venue_order_ids.is_empty());
        }

        server.abort();
    }

    #[rstest]
    #[case::working_at_cutoff("mass_working", 0, true)]
    #[case::working_before_cutoff("mass_working", 1, false)]
    #[case::filled_before_cutoff("bulk", 1, false)]
    #[tokio::test]
    async fn test_bulk_report_quote_market_side_effects_respect_window(
        #[case] route: &str,
        #[case] cutoff_offset: u64,
        #[case] emits_accepted: bool,
    ) {
        let cid = ClientOrderId::from("O-SPOT-QUOTE");
        let venue_order_id = VenueOrderId::from("V-SPOT-QUOTE");
        let (orders, executions) = quote_order_recovery_responses(
            route,
            cid,
            venue_order_id,
            Quantity::from("0.00346"),
            false,
        );
        let execution_requests = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::clone(&execution_requests);
        let router = Router::new().route(
            "/v5/execution/list",
            get(move || {
                request_count.fetch_add(1, Ordering::Relaxed);
                std::future::ready(Json(executions.clone()))
            }),
        );

        let (mut client, _, server) = order_report_client_with_routes(orders, router).await;
        let now = UnixNanos::default();
        let instruments: BybitInstrumentSpotResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_spot.json")).unwrap();
        let instrument = parse_spot_instrument(&instruments.result.list[1], now, now).unwrap();
        let instrument_id = instrument.id();
        client.http_client.cache_instrument(instrument);
        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("6"))
            .quote_quantity(true)
            .side(OrderSide::Buy)
            .build();
        client
            .dispatch_state
            .track_quote_market_order(&order, BybitProductType::Spot);
        client.dispatch_state.order_identities.insert(
            cid,
            OrderIdentity {
                instrument_id,
                strategy_id: order.strategy_id(),
                order_side: order.order_side(),
                order_type: order.order_type(),
                venue_position_id: None,
            },
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let cutoff =
            UnixNanos::from(1_761_355_905_606 * NANOSECONDS_IN_MILLISECOND + cutoff_offset);

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            now,
            true,
            Some(instrument_id),
            Some(cutoff),
            None,
            None,
            None,
            None,
        );

        let reports = client
            .generate_order_status_reports(&command)
            .await
            .unwrap();

        assert!(reports.is_empty());
        assert_eq!(execution_requests.load(Ordering::Relaxed), 0);

        if emits_accepted {
            let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
            else {
                panic!("expected quote-market order acceptance");
            };

            assert_eq!(accepted.client_order_id, cid);
            assert_eq!(accepted.venue_order_id, venue_order_id);
            assert_eq!(accepted.account_id, client.core.account_id);
        }

        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_quote_order_rest_recovery_dispatches_executions_before_status(
        #[values(
            "query",
            "single",
            "bulk",
            "mass",
            "mass_base",
            "mass_working",
            "mass_stale",
            "mass_crossed",
            "mass_repay_rest",
            "mass_other_client"
        )]
        route: &str,
        #[values(false, true)] history_complete: bool,
    ) {
        let cid = ClientOrderId::from("O-SPOT-QUOTE");
        let venue_id = VenueOrderId::from("V-SPOT-QUOTE");
        let strategy_id = StrategyId::from("S-001");

        let qty = if route == "mass_crossed" {
            Quantity::from("11")
        } else {
            Quantity::from("0.00346")
        };

        let now = UnixNanos::default();
        let (orders, executions) =
            quote_order_recovery_responses(route, cid, venue_id, qty, history_complete);

        let (mut client, cache, server) = mass_status_client(
            executions,
            false,
            Some(orders),
            Some((venue_id, route.starts_with("mass"))),
        )
        .await;
        let instruments_json = load_test_json("http_get_instruments_spot.json");
        let spot: BybitInstrumentSpotResponse = serde_json::from_str(&instruments_json).unwrap();
        let instrument = parse_spot_instrument(&spot.result.list[1], now, now).unwrap();
        let instrument_id = instrument.id();
        client.http_client.cache_instrument(instrument.clone());

        client
            .http_client
            .instruments_cache
            .store(AHashMap::from_iter([(
                instrument_id.symbol.inner(),
                instrument,
            )]));

        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(cid)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("6"))
            .quote_quantity(true)
            .side(OrderSide::Buy)
            .build();

        if route == "mass_other_client" {
            assert_quote_startup_recovery_from_other_client(
                &mut client,
                &cache,
                order,
                venue_id,
                qty,
                history_complete,
            )
            .await;
            server.abort();
            return;
        }

        if route.starts_with("mass") {
            assert_quote_startup_recovery(
                &mut client,
                &cache,
                order,
                venue_id,
                qty,
                route,
                history_complete,
            )
            .await;
            server.abort();
            return;
        }

        client
            .dispatch_state
            .track_quote_market_order(&order, BybitProductType::Spot);
        client.dispatch_state.order_identities.insert(
            cid,
            OrderIdentity {
                instrument_id,
                strategy_id,
                order_side: OrderSide::Buy,
                order_type: OrderType::Market,
                venue_position_id: None,
            },
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let final_reports = match route {
            "query" => {
                client
                    .query_order(QueryOrder::new(
                        client.emitter.trader_id(),
                        Some(*BYBIT_CLIENT_ID),
                        strategy_id,
                        instrument_id,
                        cid,
                        Some(venue_id),
                        UUID4::new(),
                        now,
                        None,
                        None,
                        None,
                    ))
                    .unwrap();
                wait_for_spawned_tasks(&client).await;
                Vec::new()
            }
            "single" => {
                let command = GenerateOrderStatusReport::new(
                    UUID4::new(),
                    now,
                    Some(instrument_id),
                    Some(cid),
                    Some(venue_id),
                    None,
                    None,
                    None,
                );

                let result = client.generate_order_status_report(&command).await;
                assert_eq!(result.is_ok(), history_complete);
                result.ok().flatten().into_iter().collect()
            }
            _ => {
                let command = GenerateOrderStatusReports::new(
                    UUID4::new(),
                    now,
                    false,
                    Some(instrument_id),
                    None,
                    None,
                    None,
                    None,
                    None,
                );

                client
                    .generate_order_status_reports(&command)
                    .await
                    .unwrap()
            }
        };

        assert!(
            matches!(rx.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Accepted(event)) if event.venue_order_id == venue_id)
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Updated(event)) if event.quantity == qty && !event.is_quote_quantity)
        );

        if history_complete {
            let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.try_recv().unwrap() else {
                panic!("expected the venue execution before the terminal status");
            };

            assert_eq!(fill.client_order_id, Some(cid));
            assert_eq!(fill.venue_order_id, venue_id);
            assert_eq!(fill.last_qty, qty);
            assert_eq!(
                fill.trade_id.as_str(),
                "e0cbe81d-0f18-5866-9415-cf319b5dab3b"
            );
            assert_eq!(fill.commission, Money::from("0.015 USDT"));

            let status = if route == "query" {
                let ExecutionEvent::Report(ExecutionReport::Order(status)) = rx.try_recv().unwrap()
                else {
                    panic!("expected the terminal status after the venue execution");
                };

                *status
            } else {
                let [status]: [OrderStatusReport; 1] = final_reports.try_into().unwrap();
                status
            };

            assert_eq!(status.order_status, OrderStatus::Filled);
            assert_eq!(status.quantity, qty);
        } else {
            assert!(final_reports.is_empty());
        }

        assert_eq!(
            client.dispatch_state.order_identities.contains_key(&cid),
            !history_complete
        );
        assert!(rx.try_recv().is_err());
        server.abort();
    }

    fn quote_order_recovery_responses(
        route: &str,
        cid: ClientOrderId,
        venue_id: VenueOrderId,
        qty: Quantity,
        history_complete: bool,
    ) -> (serde_json::Value, serde_json::Value) {
        let orders_json = load_test_json("http_get_orders_realtime.json");
        let mut orders: serde_json::Value = serde_json::from_str(&orders_json).unwrap();
        orders["result"]["category"] = serde_json::json!("spot");
        orders["result"]["nextPageCursor"] = serde_json::json!("");
        orders["result"]["list"].as_array_mut().unwrap().truncate(1);
        let row = &mut orders["result"]["list"][0];
        row["orderId"] = serde_json::json!(venue_id.as_str());
        row["orderLinkId"] = serde_json::json!(cid.as_str());
        row["orderStatus"] = serde_json::json!(match route {
            "mass_working" | "mass_stale" => "PartiallyFilled",
            _ => "Filled",
        });
        row["orderType"] = serde_json::json!("Market");
        row["marketUnit"] = serde_json::json!("quoteCoin");
        row["qty"] = serde_json::json!("6");

        row["cumExecQty"] = if route == "mass_stale" {
            serde_json::json!("0.001")
        } else {
            serde_json::json!(qty.to_string())
        };

        row["avgPrice"] = serde_json::json!("1700.00");

        let execution_json = load_test_json("http_get_executions.json");
        let mut executions: serde_json::Value = serde_json::from_str(&execution_json).unwrap();
        executions["result"]["category"] = serde_json::json!("spot");
        executions["result"]["nextPageCursor"] = serde_json::json!("");
        executions["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(usize::from(history_complete));
        if history_complete {
            let row = &mut executions["result"]["list"][0];
            row["symbol"] = serde_json::json!("ETHUSDT");
            row["orderId"] = serde_json::json!(venue_id.as_str());
            row["orderLinkId"] = serde_json::json!("");

            row["execQty"] = if route == "mass_base" {
                serde_json::json!("0.00246")
            } else {
                serde_json::json!(qty.to_string())
            };

            row["execPrice"] = serde_json::json!("1700.00");
        }

        (orders, executions)
    }

    async fn assert_quote_startup_recovery(
        client: &mut BybitExecutionClient,
        cache: &RefCell<Cache>,
        mut order: OrderAny,
        venue_id: VenueOrderId,
        qty: Quantity,
        route: &str,
        history_complete: bool,
    ) {
        let cid = order.client_order_id();
        let account = client.core.account_id;
        let now = UnixNanos::default();
        let working = route == "mass_working";
        let converted = route == "mass_base";
        let prior_trade = TradeId::from("PERSISTED-TRADE");
        order
            .apply(TestOrderEventStubs::submitted(&order, account))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, venue_id))
            .unwrap();

        if converted {
            let instrument = &client.http_client.instruments_cache.load()[&order.symbol().inner()];
            order
                .apply(OrderEventAny::Updated(OrderUpdated::new(
                    order.trader_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    cid,
                    qty,
                    UUID4::new(),
                    now,
                    now,
                    true,
                    Some(venue_id),
                    Some(account),
                    None,
                    None,
                    None,
                    false,
                    None,
                )))
                .unwrap();
            order
                .apply(TestOrderEventStubs::filled(
                    &order,
                    instrument,
                    Some(prior_trade),
                    None,
                    Some(Price::from("1699.99")),
                    Some(Quantity::from("0.001")),
                    None,
                    None,
                    Some(now),
                    Some(account),
                ))
                .unwrap();
        }

        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        client.config.product_types = vec![BybitProductType::Spot];
        client.dispatch_state = Arc::new(WsDispatchState::new(false));
        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        client.dispatch_state.set_repay_sender(repay_tx);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        restore_quote_market_orders(&client.core, &client.dispatch_state, None).unwrap();
        assert_eq!(
            client
                .dispatch_state
                .order_venue_ids
                .get(&cid)
                .map(|id| *id),
            Some(venue_id)
        );

        let result = client.generate_mass_status(None).await;
        assert_eq!(result.is_ok(), history_complete);

        if let Ok(Some(mass)) = result {
            let report = &mass.order_reports()[&venue_id];

            let expected_status = if working {
                OrderStatus::PartiallyFilled
            } else {
                OrderStatus::Filled
            };

            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.order_status, expected_status);
            assert_eq!(
                report.quantity,
                if working { Quantity::from("6") } else { qty }
            );
            let fill = &mass.fill_reports()[&venue_id][0];
            assert_eq!(fill.client_order_id, Some(cid));
            assert_eq!(
                fill.last_qty,
                if converted {
                    Quantity::from("0.00246")
                } else {
                    qty
                },
            );
            assert!(client.dispatch_state.tracks_quote_market_order(report));

            if !working && !converted {
                let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) =
                    rx.try_recv().unwrap()
                else {
                    panic!("expected terminal base quantity before the live fill");
                };

                let updated = cache.borrow_mut().update_order(&update).unwrap();
                assert_eq!(updated.quantity(), qty);
                assert!(!updated.is_quote_quantity());
            }

            if converted {
                let mut prior = fill.clone();
                prior.trade_id = prior_trade;
                prior.last_qty = Quantity::from("0.001");
                dispatch_quote_startup_replay(client, &prior);
            }

            assert!(rx.try_recv().is_err());

            if route == "mass_repay_rest" {
                recover_quote_startup_fill_via_rest(client, &mut rx, report, fill).await;
            } else {
                dispatch_quote_startup_replay(client, fill);

                let ExecutionEvent::Order(event @ OrderEventAny::Filled(_)) =
                    rx.try_recv().unwrap()
                else {
                    panic!("the genuine live fill must stay eligible");
                };

                let updated = cache.borrow_mut().update_order(&event).unwrap();
                assert_eq!(updated.filled_qty(), qty);
                assert!(updated.trade_ids().contains(&&fill.trade_id));
                assert_eq!(updated.status(), expected_status);
                assert_quote_replay_after_working_report(client, report, fill);
            }
        }

        assert!(rx.try_recv().is_err());
        assert!(repay_rx.try_recv().is_err());
    }

    async fn assert_quote_startup_recovery_from_other_client(
        client: &mut BybitExecutionClient,
        cache: &RefCell<Cache>,
        mut order: OrderAny,
        venue_id: VenueOrderId,
        qty: Quantity,
        history_complete: bool,
    ) {
        let cid = order.client_order_id();
        let account = client.core.account_id;
        order
            .apply(TestOrderEventStubs::submitted(&order, account))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, venue_id))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(ClientId::from("PREVIOUS-BYBIT")), false)
            .unwrap();

        client.config.product_types = vec![BybitProductType::Spot];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        restore_quote_market_orders(&client.core, &client.dispatch_state, None).unwrap();

        let result = client.generate_mass_status(None).await;
        if history_complete {
            let mass = result.unwrap().unwrap();
            let report = &mass.order_reports()[&venue_id];
            let fills = &mass.fill_reports()[&venue_id];
            assert_eq!(report.order_status, OrderStatus::Filled);
            assert_eq!(report.quantity, qty);
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].client_order_id, Some(cid));
            assert_eq!(fills[0].last_qty, qty);
            assert_eq!(
                fills[0].trade_id,
                TradeId::from("e0cbe81d-0f18-5866-9415-cf319b5dab3b")
            );
            assert_eq!(fills[0].commission, Money::from("0.0150 USDT"));
            assert!(!client.dispatch_state.tracks_quote_market_order(report));
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("incomplete execution history"));
        }

        assert!(!client.dispatch_state.order_identities.contains_key(&cid));
        assert!(rx.try_recv().is_err());
    }

    fn assert_quote_replay_after_working_report(
        client: &BybitExecutionClient,
        terminal: &OrderStatusReport,
        fill: &FillReport,
    ) {
        let mut working = terminal.clone();
        working.order_status = OrderStatus::PartiallyFilled;
        cache_reconciliation_order_identity(
            client.core.account_id,
            Some(&client.core),
            &client.dispatch_state,
            &working,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        );
        assert!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&working.client_order_id.unwrap())
        );
        dispatch_quote_startup_replay(client, fill);
    }

    #[tokio::test]
    async fn test_quote_mass_status_repairs_quote_flag_on_filled_order() {
        let cid = ClientOrderId::from("O-SPOT-QUOTE-CLOSED");
        let vid = VenueOrderId::from("V-SPOT-QUOTE-CLOSED");
        let qty = Quantity::from("0.00346");
        let now = UnixNanos::default();
        let (orders, mut executions) = quote_order_recovery_responses("mass", cid, vid, qty, true);
        let trade_id = TradeId::from("PERSISTED-VENUE-TRADE");
        executions["result"]["list"][0]["execId"] = serde_json::json!(trade_id.as_str());
        let (mut client, cache, server) =
            mass_status_client(executions, false, Some(orders), Some((vid, true))).await;
        let account = client.core.account_id;
        let spot: BybitInstrumentSpotResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_spot.json")).unwrap();
        let instrument = parse_spot_instrument(&spot.result.list[1], now, now).unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(cid)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("6"))
            .quote_quantity(true)
            .side(OrderSide::Buy)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, vid))
            .unwrap();
        order
            .apply(OrderEventAny::Updated(OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                cid,
                qty,
                UUID4::new(),
                now,
                now,
                true,
                Some(vid),
                Some(account),
                None,
                None,
                None,
                true,
                None,
            )))
            .unwrap();
        order
            .apply(TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(trade_id),
                None,
                Some(Price::from("1700.00")),
                Some(qty),
                None,
                None,
                Some(now),
                Some(account),
            ))
            .unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(order.is_quote_quantity());
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        client.config.product_types = vec![BybitProductType::Spot];
        client.http_client.cache_instrument(instrument.clone());

        client
            .http_client
            .instruments_cache
            .store(AHashMap::from_iter([(
                instrument.symbol().inner(),
                instrument,
            )]));

        let (repay_tx, mut repay_rx) = tokio::sync::mpsc::unbounded_channel();
        client.dispatch_state.set_repay_sender(repay_tx);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        restore_quote_market_orders(&client.core, &client.dispatch_state, None).unwrap();
        assert!(!client.dispatch_state.order_identities.contains_key(&cid));

        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        let reports = mass.order_reports();
        let report = &reports[&vid];

        let ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) = rx.try_recv().unwrap()
        else {
            panic!("expected a correction for the persisted quote flag");
        };

        let updated = cache.borrow_mut().update_order(&event).unwrap();
        assert_eq!(updated.status(), OrderStatus::Filled);
        assert_eq!(updated.quantity(), qty);
        assert_eq!(updated.filled_qty(), qty);
        assert_eq!(updated.trade_ids(), vec![&trade_id]);
        assert!(!updated.is_quote_quantity());
        assert!(!client.dispatch_state.tracks_quote_market_order(report));
        assert!(rx.try_recv().is_err());
        assert!(repay_rx.try_recv().is_err());
        server.abort();
    }

    async fn recover_quote_startup_fill_via_rest(
        client: &BybitExecutionClient,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        report: &OrderStatusReport,
        fill: &FillReport,
    ) {
        let cid = report.client_order_id.unwrap();
        let strategy_id = client.core.cache().order(&cid).unwrap().strategy_id();
        client
            .query_order(QueryOrder::new(
                client.emitter.trader_id(),
                Some(*BYBIT_CLIENT_ID),
                strategy_id,
                report.instrument_id,
                cid,
                Some(report.venue_order_id),
                UUID4::new(),
                report.ts_init,
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(client).await;
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Report(ExecutionReport::Fill(event))
                if event.trade_id == fill.trade_id && event.last_qty == fill.last_qty
                    && event.commission == fill.commission
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Report(ExecutionReport::Order(event))
                if event.order_status == OrderStatus::Filled && event.quantity == report.quantity
        ));
    }

    fn dispatch_quote_startup_replay(client: &BybitExecutionClient, fill: &FillReport) {
        use crate::websocket::messages::{BybitWsAccountExecutionMsg, BybitWsMessage};

        let json = load_test_json("ws_account_execution.json");
        let mut message: BybitWsAccountExecutionMsg = serde_json::from_str(&json).unwrap();
        let row = &mut message.data[0];
        row.category = BybitProductType::Spot;
        row.symbol = Ustr::from("ETHUSDT");
        row.order_id = Ustr::from(fill.venue_order_id.as_str());
        row.order_link_id = Ustr::from(fill.client_order_id.unwrap().as_str());
        row.exec_id = fill.trade_id.to_string();
        row.exec_qty = fill.last_qty.to_string();
        row.side = BybitOrderSide::Buy;
        row.leaves_qty = String::from("0");

        dispatch_ws_message(
            &BybitWsMessage::AccountExecution(message),
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );
    }

    #[rstest]
    fn test_restore_quote_market_order_preserves_inferred_fill() {
        use nautilus_execution::reconciliation::create_inferred_reconciliation_trade_id;

        let (client, cache) = test_execution_client();
        let account = client.core.account_id;
        let vid = VenueOrderId::from("V-BYBIT-QUOTE");
        let cid = ClientOrderId::from("O-BYBIT-QUOTE");
        let pid = PositionId::from("P-BYBIT-QUOTE");
        let now = UnixNanos::default();
        let qty = Quantity::from("0.001");
        let price = Price::from("1700.01");
        let source: BybitInstrumentSpotResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_spot.json")).unwrap();
        let instrument = parse_spot_instrument(&source.result.list[1], now, now).unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(cid)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("6"))
            .quote_quantity(true)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, vid))
            .unwrap();
        let trade_id = create_inferred_reconciliation_trade_id(
            account,
            instrument.id(),
            cid,
            Some(vid),
            OrderSide::Buy,
            OrderType::Market,
            qty,
            qty,
            price,
            pid,
            now,
        );

        let OrderEventAny::Filled(mut fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(trade_id),
            Some(pid),
            Some(price),
            Some(qty),
            None,
            None,
            Some(now),
            Some(account),
        ) else {
            unreachable!()
        };

        fill.reconciliation = true;
        order.apply(OrderEventAny::Filled(fill)).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let error = restore_quote_market_orders(&client.core, &client.dispatch_state, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(cid.as_str()) && error.contains(trade_id.as_str()),
            "{error}"
        );
        let restored = cache.borrow().order_owned(&cid).unwrap();
        assert_eq!(restored.filled_qty(), qty);
        assert_eq!(restored.trade_ids(), vec![&trade_id]);
        assert!(!client.dispatch_state.order_identities.contains_key(&cid));
    }

    async fn granular_report_client(
        router: Router,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, cache) = test_execution_client();
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            10,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        client.http_client.cache_instrument(instrument.into());
        (client, cache, server)
    }

    fn gated_report_response(
        response: serde_json::Value,
        requests: tokio::sync::mpsc::UnboundedSender<Uri>,
        release: Arc<tokio::sync::Semaphore>,
    ) -> MethodRouter {
        get(move |uri: Uri| {
            let response = response.clone();
            let requests = requests.clone();
            let release = Arc::clone(&release);

            async move {
                requests.send(uri).unwrap();
                release.acquire().await.unwrap().forget();
                Json(response)
            }
        })
    }

    async fn mass_status_client(
        execution_response: serde_json::Value,
        position_fails: bool,
        order_response: Option<serde_json::Value>,
        expected_scoped_execution: Option<(VenueOrderId, bool)>,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        let empty = serde_json::json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {"list": [], "nextPageCursor": ""},
            "retExtInfo": {},
            "time": 1_761_355_906_606_i64
        });

        let position_response = if position_fails {
            serde_json::json!({
                "retCode": 10001,
                "retMsg": "position request failed",
                "result": {},
                "retExtInfo": {},
                "time": 1_761_355_906_606_i64
            })
        } else {
            empty.clone()
        };

        let realtime = order_response.clone().unwrap_or_else(|| empty.clone());
        let history = order_response.unwrap_or(empty);
        let stale_quote = expected_scoped_execution.is_some_and(|(_, startup)| startup)
            && realtime["result"]["list"][0]["cumExecQty"] == "0.001";

        let router = Router::new()
            .route(
                "/v5/order/realtime",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let mut response = realtime.clone();
                    if stale_quote && params.contains_key("orderId") {
                        let row = &mut response["result"]["list"][0];
                        assert_eq!(
                            params.get("orderId").map(String::as_str),
                            row["orderId"].as_str()
                        );
                        row["orderStatus"] = serde_json::json!("Filled");
                        row["cumExecQty"] = serde_json::json!("0.00346");
                    }

                    std::future::ready(Json(response))
                }),
            )
            .route(
                "/v5/order/history",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    assert_eq!(params.get("startTime"), None);
                    assert_eq!(params.get("endTime"), None);
                    std::future::ready(Json(history.clone()))
                }),
            )
            .route(
                "/v5/execution/list",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let mut response = execution_response.clone();

                    if let Some((id, allow_bulk)) = expected_scoped_execution {
                        let order_id = params.get("orderId").map(String::as_str);
                        if allow_bulk && order_id.is_none() {
                            response["result"]["list"] = serde_json::json!([]);
                        } else {
                            assert_eq!(order_id, Some(id.as_str()));
                        }
                    }

                    std::future::ready(Json(response))
                }),
            )
            .route(
                "/v5/position/list",
                get(move || std::future::ready(Json(position_response.clone()))),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, cache) = test_execution_client();
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        client.http_client.cache_instrument(instrument.into());
        (client, cache, server)
    }

    fn assert_websocket_fill_delivery(
        client: &BybitExecutionClient,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
    ) {
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = instrument_id;
        let instrument: InstrumentAny = instrument.into();

        client
            .http_client
            .instruments_cache
            .store(AHashMap::from_iter([(
                instrument_id.symbol.inner(),
                instrument,
            )]));
        cache_fee_rates(client, instrument_id);
        let json = crate::common::testing::load_test_json("ws_account_execution_fast.json");
        let mut fast: crate::websocket::messages::BybitWsAccountExecutionFastMsg =
            serde_json::from_str(&json).unwrap();
        fast.data[0].category = BybitProductType::Linear;
        fast.data[0].symbol = Ustr::from("ETHUSDT");
        fast.data[0].exec_id = "f1dce92e-1g29-6977-a526-dg420c6ecb4c".to_string();
        fast.data[0].exec_price = "3000.00".to_string();
        fast.data[0].exec_qty = "0.5".to_string();
        fast.data[0].order_id = venue_order_id.as_str().into();
        fast.data[0].order_link_id = client_order_id.as_str().into();
        fast.data[0].side = BybitOrderSide::Sell;
        fast.data[0].is_maker = false;

        dispatch_ws_message(
            &crate::websocket::messages::BybitWsMessage::AccountExecutionFast(fast),
            client.core.account_id,
            &client.http_client.instruments_cache.load(),
            client.clock,
            &client.dispatch_state,
            &client.emitter,
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                assert_eq!(report.client_order_id, Some(client_order_id));
                assert_eq!(report.last_qty, Quantity::from("0.5"));
                assert_eq!(
                    report.trade_id.as_str(),
                    "f1dce92e-1g29-6977-a526-dg420c6ecb4c"
                );
            }
            other => panic!("Expected FillReport, found {other:?}"),
        }

        assert!(rx.try_recv().is_err());
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert!(
            !client
                .dispatch_state
                .order_venue_ids
                .contains_key(&client_order_id)
        );
        assert!(
            !client
                .dispatch_state
                .terminal_order_quantities
                .contains_key(&client_order_id)
        );
    }

    #[rstest]
    #[case::success(false)]
    #[case::position_failure(true)]
    #[tokio::test]
    async fn test_mass_status_does_not_suppress_websocket_fill(#[case] position_fails: bool) {
        let mut response: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        response["result"]["nextPageCursor"] = serde_json::json!("");
        let (mut client, _cache, server) =
            mass_status_client(response, position_fails, None, None).await;
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let client_order_id = ClientOrderId::from("test-order-002");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        client.config.load_ids = Some(vec![instrument_id]);
        let venue_order_id = VenueOrderId::from("7b954230-6a41-3ba8-bc20-26d20ab44b83");
        client.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("S-001"),
                order_side: OrderSide::Sell,
                order_type: OrderType::Limit,
                venue_position_id: None,
            },
        );

        record_venue_order_id(client_order_id, venue_order_id, &client.dispatch_state);
        client
            .dispatch_state
            .terminal_order_quantities
            .insert(client_order_id, Quantity::from("0.5"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let result = client.generate_mass_status(None).await;

        if position_fails {
            assert!(result.is_err());
        } else {
            assert!(result.unwrap().is_some());
        }

        assert!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        assert_websocket_fill_delivery(
            &client,
            &mut rx,
            client_order_id,
            instrument_id,
            venue_order_id,
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_option_fill_report_task_preserves_order_filter_and_pagination_error() {
        let symbol = "BTC-26JUN26-100000-C";
        let instrument_id = InstrumentId::from("BTC-26JUN26-100000-C-OPTION.BYBIT");
        let order_id = VenueOrderId::from("option-order");
        let mut response: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_executions.json")).unwrap();
        response["result"]["category"] = serde_json::json!("option");
        response["result"]["nextPageCursor"] = serde_json::json!("page-2");
        response["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        response["result"]["list"][0]["symbol"] = serde_json::json!(symbol);
        response["result"]["list"][0]["orderId"] = serde_json::json!(order_id.as_str());
        let (requests, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/v5/execution/list",
            gated_report_response(response, requests, Arc::new(tokio::sync::Semaphore::new(4))),
        );
        let (client, _, server) = granular_report_client(router).await;
        let command = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .instrument_id(Some(instrument_id))
            .venue_order_id(Some(order_id))
            .build()
            .unwrap();

        let inline = client
            .generate_fill_reports(command.clone())
            .await
            .unwrap_err();
        let task = client.generate_fill_reports_task(&command).unwrap();
        tokio::spawn(task.collection).await.unwrap();
        let owned = (task.finish)().unwrap_err();

        let expected = r#"/v5/execution/list pagination cursor did not advance from "page-2""#;
        assert_eq!(inline.to_string(), expected);
        assert_eq!(owned.to_string(), expected);

        for cursor in [None, Some("page-2"), None, Some("page-2")] {
            let request = observed.try_recv().unwrap();
            let query: AHashMap<String, String> =
                serde_urlencoded::from_str(request.query().unwrap()).unwrap();
            assert_eq!(query.get("category").map(String::as_str), Some("option"));
            assert_eq!(query.get("symbol").map(String::as_str), Some(symbol));
            assert_eq!(
                query.get("orderId").map(String::as_str),
                Some(order_id.as_str())
            );
            assert_eq!(query.get("cursor").map(String::as_str), cursor);
        }

        assert!(observed.try_recv().is_err());
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_granular_report_tasks_see_instrument_update_during_reads() {
        let mut fills: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_executions.json")).unwrap();
        fills["result"]["nextPageCursor"] = serde_json::json!("");
        fills["result"]["list"][1]["execPrice"] = serde_json::json!("3000.1234");
        fills["result"]["list"][1]["execQty"] = serde_json::json!("0.51234");
        let mut positions: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_positions.json")).unwrap();
        let mut position = positions["result"]["list"][1].take();
        position["size"] = serde_json::json!("5.01234");
        positions["result"]["list"] = serde_json::json!([position]);
        positions["result"]["nextPageCursor"] = serde_json::json!("");

        let (requests, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let router = Router::new()
            .route(
                "/v5/execution/list",
                gated_report_response(fills, requests.clone(), Arc::clone(&release)),
            )
            .route(
                "/v5/position/list",
                gated_report_response(positions, requests, Arc::clone(&release)),
            );
        let (mut client, _, server) = granular_report_client(router).await;
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let order_id = VenueOrderId::from("7b954230-6a41-3ba8-bc20-26d20ab44b83");
        let ts_event = UnixNanos::from(1_672_282_822_529_000_000);
        let fill_command = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .instrument_id(Some(instrument_id))
            .venue_order_id(Some(order_id))
            .start(Some(ts_event))
            .end(Some(ts_event))
            .build()
            .unwrap();
        let position_command = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .instrument_id(Some(instrument_id))
            .build()
            .unwrap();
        let fill = client.generate_fill_reports_task(&fill_command).unwrap();
        let position = client
            .generate_position_status_reports_task(&position_command)
            .unwrap();
        let core_thread = thread::current().id();

        let fill_worker = tokio::spawn(async move {
            fill.collection.await;
            thread::current().id()
        });

        let position_worker = tokio::spawn(async move {
            position.collection.await;
            thread::current().id()
        });

        let mut in_flight = tokio::time::timeout(Duration::from_secs(5), async {
            [
                observed.recv().await.unwrap(),
                observed.recv().await.unwrap(),
            ]
        })
        .await
        .unwrap();

        let mut update = crypto_perpetual_ethusdt();
        update.id = instrument_id;
        update.price_precision = 4;
        update.price_increment = Price::from("0.0001");
        update.size_precision = 5;
        update.size_increment = Quantity::from("0.00001");
        client.on_instrument(update.into());
        release.add_permits(2);
        assert_ne!(fill_worker.await.unwrap(), core_thread);
        assert_ne!(position_worker.await.unwrap(), core_thread);
        let in_flight_fills = (fill.finish)().unwrap();
        let in_flight_positions = (position.finish)().unwrap();

        release.add_permits(4);
        let inline_fills = client
            .generate_fill_reports(fill_command.clone())
            .await
            .unwrap();
        let inline_positions = client
            .generate_position_status_reports(&position_command)
            .await
            .unwrap();
        let fill = client.generate_fill_reports_task(&fill_command).unwrap();
        let position = client
            .generate_position_status_reports_task(&position_command)
            .unwrap();

        tokio::spawn(fill.collection).await.unwrap();

        tokio::spawn(position.collection).await.unwrap();

        in_flight.sort_unstable_by(|a, b| a.path().cmp(b.path()));
        assert_eq!(
            in_flight.each_ref().map(Uri::path),
            ["/v5/execution/list", "/v5/position/list"]
        );
        let fill_query: AHashMap<String, String> =
            serde_urlencoded::from_str(in_flight[0].query().unwrap()).unwrap();
        let position_query: AHashMap<String, String> =
            serde_urlencoded::from_str(in_flight[1].query().unwrap()).unwrap();

        let expected_fill_query = [
            ("category", "linear"),
            ("symbol", "ETHUSDT"),
            ("startTime", "1672282822529"),
            ("endTime", "1672282822529"),
            ("limit", "100"),
        ];

        let expected_position_query = [
            ("category", "linear"),
            ("symbol", "ETHUSDT"),
            ("limit", "200"),
        ];

        assert_eq!(
            fill_query,
            expected_fill_query
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        );
        assert_eq!(
            position_query,
            expected_position_query
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        );
        assert_eq!(inline_fills.len(), 1);
        assert_eq!(inline_positions.len(), 1);

        for mut reports in [in_flight_fills, (fill.finish)().unwrap()] {
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].last_px.as_decimal(), dec!(3000.1234));
            assert_eq!(reports[0].last_px.precision, 4);
            assert_eq!(reports[0].last_qty.as_decimal(), dec!(0.51234));
            assert_eq!(reports[0].last_qty.precision, 5);
            reports[0].report_id = inline_fills[0].report_id;
            reports[0].ts_init = inline_fills[0].ts_init;
            assert_eq!(reports, inline_fills);
        }

        for mut reports in [in_flight_positions, (position.finish)().unwrap()] {
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].quantity.as_decimal(), dec!(5.01234));
            assert_eq!(reports[0].quantity.precision, 5);
            reports[0].report_id = inline_positions[0].report_id;
            reports[0].ts_init = inline_positions[0].ts_init;
            assert_eq!(reports, inline_positions);
        }

        server.abort();
    }

    #[rstest]
    #[case::aborted(false)]
    #[case::stopped(true)]
    #[tokio::test]
    async fn test_granular_report_tasks_stop_with_pending_http_reads(#[case] stop: bool) {
        let (requests, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let router = Router::new()
            .route(
                "/v5/execution/list",
                gated_report_response(
                    serde_json::Value::Null,
                    requests.clone(),
                    Arc::clone(&release),
                ),
            )
            .route(
                "/v5/position/list",
                gated_report_response(serde_json::Value::Null, requests, Arc::clone(&release)),
            );
        let (mut client, _, server) = granular_report_client(router).await;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let fill_command = GenerateFillReportsBuilder::default()
            .instrument_id(Some(instrument_id))
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let position_command = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .instrument_id(Some(instrument_id))
            .build()
            .unwrap();
        let fill = client.generate_fill_reports_task(&fill_command).unwrap();
        let position = client
            .generate_position_status_reports_task(&position_command)
            .unwrap();

        let fill_worker = tokio::spawn(fill.collection);

        let position_worker = tokio::spawn(position.collection);

        let mut in_flight = tokio::time::timeout(Duration::from_secs(5), async {
            [
                observed.recv().await.unwrap(),
                observed.recv().await.unwrap(),
            ]
        })
        .await
        .unwrap();

        if stop {
            client.stop().unwrap();
        } else {
            fill_worker.abort();
            position_worker.abort();
        }

        let (fill_result, position_result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(fill_worker, position_worker)
        })
        .await
        .unwrap();

        release.add_permits(2);

        in_flight.sort_unstable_by(|a, b| a.path().cmp(b.path()));
        assert_eq!(
            in_flight.each_ref().map(Uri::path),
            ["/v5/execution/list", "/v5/position/list"]
        );

        if stop {
            fill_result.unwrap();
            position_result.unwrap();

            for error in [
                (fill.finish)().unwrap_err(),
                (position.finish)().unwrap_err(),
            ] {
                assert!(matches!(
                    error.downcast_ref::<BybitHttpError>(),
                    Some(BybitHttpError::Canceled(_))
                ));
            }
        } else {
            assert!(fill_result.unwrap_err().is_cancelled());
            assert!(position_result.unwrap_err().is_cancelled());
            drop(fill.finish);
            drop(position.finish);
        }

        assert!(observed.try_recv().is_err());
        assert!(events.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case::concurrent_accepted(true, true)]
    #[case::concurrent_discarded(true, false)]
    #[case::after_acceptance(false, true)]
    #[case::after_discard(false, false)]
    #[tokio::test]
    async fn test_generate_fill_reports_does_not_suppress_websocket_fill(
        #[case] concurrent: bool,
        #[case] accepted: bool,
    ) {
        let mut response: serde_json::Value = serde_json::from_str(
            &crate::common::testing::load_test_json("http_get_executions.json"),
        )
        .unwrap();
        response["result"]["nextPageCursor"] = serde_json::json!("");
        response["result"]["list"][0]["symbol"] = serde_json::json!("ETHUSDT");
        let (requests, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(1));
        let router = Router::new().route(
            "/v5/execution/list",
            gated_report_response(response, requests, Arc::clone(&release)),
        );
        let (mut client, _cache, server) = granular_report_client(router).await;
        Arc::get_mut(&mut client.dispatch_state)
            .unwrap()
            .fast_execution = true;
        let client_order_id = ClientOrderId::from("test-order-002");
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let venue_order_id = VenueOrderId::from("7b954230-6a41-3ba8-bc20-26d20ab44b83");
        client.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("S-001"),
                order_side: OrderSide::Sell,
                order_type: OrderType::Limit,
                venue_position_id: None,
            },
        );

        record_venue_order_id(client_order_id, venue_order_id, &client.dispatch_state);
        client
            .dispatch_state
            .terminal_order_quantities
            .insert(client_order_id, Quantity::from("0.5"));

        let command = GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(venue_order_id),
            None,
            None,
            None,
            None,
            None,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let reports = client.generate_fill_reports(command.clone()).await.unwrap();
        let inline_request = observed.try_recv().unwrap();
        let task = client.generate_fill_reports_task(&command).unwrap();
        let worker = tokio::spawn(task.collection);
        let owned_request = tokio::time::timeout(Duration::from_secs(5), observed.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(owned_request, inline_request);
        assert!(
            client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );

        let assert_delivery = |events: &mut _| {
            assert_websocket_fill_delivery(
                &client,
                events,
                client_order_id,
                instrument_id,
                venue_order_id,
            );
        };

        if concurrent {
            assert_delivery(&mut rx);
        }

        release.add_permits(1);
        worker.await.unwrap();

        if accepted {
            let mut owned = (task.finish)().unwrap();
            assert_eq!(owned.len(), 1);
            owned[0].report_id = reports[0].report_id;
            owned[0].ts_init = reports[0].ts_init;
            assert_eq!(owned, reports);
        } else {
            drop(task.finish);
        }

        if !concurrent {
            assert_delivery(&mut rx);
        }

        assert!(rx.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case(TimeInForce::Gtc, Ok(Some(BybitTimeInForce::Gtc)))]
    #[case(TimeInForce::Gtd, Ok(Some(BybitTimeInForce::Gtc)))]
    #[case(TimeInForce::Ioc, Ok(Some(BybitTimeInForce::Ioc)))]
    #[case(TimeInForce::Fok, Ok(Some(BybitTimeInForce::Fok)))]
    #[case(
        TimeInForce::Day,
        Err(OrderDeniedReason::UnsupportedTimeInForce(TimeInForce::Day))
    )]
    #[case(
        TimeInForce::AtTheOpen,
        Err(OrderDeniedReason::UnsupportedTimeInForce(TimeInForce::AtTheOpen))
    )]
    #[case(
        TimeInForce::AtTheClose,
        Err(OrderDeniedReason::UnsupportedTimeInForce(TimeInForce::AtTheClose))
    )]
    fn test_ws_params_time_in_force(
        #[case] tif: TimeInForce,
        #[case] expected: Result<Option<BybitTimeInForce>, OrderDeniedReason>,
    ) {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(InstrumentId::from("BTCUSDT-LINEAR.BYBIT"))
            .time_in_force(tif)
            .quantity(Quantity::from("0.02"))
            .price(Price::from("10000.00"));

        if tif == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from(1_900_000_000_000_000_000));
        }

        let order = builder.build();
        let params = BybitExecutionClient::build_ws_place_params(
            &order,
            BybitProductType::Linear,
            "BTCUSDT",
            &BybitTpSlParams::default(),
            None,
            None,
        );
        assert_eq!(
            params
                .map(|p| p.time_in_force)
                .map_err(|e| e.downcast::<OrderDeniedReason>().unwrap()),
            expected,
        );
    }

    #[rstest]
    #[case::spot_market_base(
        BybitProductType::Spot,
        BybitOrderType::Market,
        false,
        Some(BybitMarketUnit::BaseCoin)
    )]
    #[case::spot_market_quote(
        BybitProductType::Spot,
        BybitOrderType::Market,
        true,
        Some(BybitMarketUnit::QuoteCoin)
    )]
    #[case::spot_limit(BybitProductType::Spot, BybitOrderType::Limit, true, None)]
    #[case::linear_market(BybitProductType::Linear, BybitOrderType::Market, true, None)]
    fn test_ws_params_market_unit(
        #[case] product_type: BybitProductType,
        #[case] order_type: BybitOrderType,
        #[case] is_quote_quantity: bool,
        #[case] expected: Option<BybitMarketUnit>,
    ) {
        let params = BybitWsPlaceOrderParams {
            category: product_type,
            symbol: ustr::Ustr::from("BTCUSDT"),
            side: BybitOrderSide::Buy,
            order_type,
            qty: "1.0".to_string(),
            is_leverage: None,
            market_unit: spot_market_unit(product_type, order_type, is_quote_quantity),
            price: None,
            time_in_force: None,
            order_link_id: None,
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type: None,
            mmp: None,
            position_idx: None,
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };

        assert_eq!(params.market_unit, expected);
    }

    #[rstest]
    #[case::market(OrderType::Market, BybitOrderType::Market, false)]
    #[case::limit(OrderType::Limit, BybitOrderType::Limit, false)]
    #[case::stop_market(OrderType::StopMarket, BybitOrderType::Market, true)]
    #[case::stop_limit(OrderType::StopLimit, BybitOrderType::Limit, true)]
    #[case::market_if_touched(OrderType::MarketIfTouched, BybitOrderType::Market, true)]
    #[case::limit_if_touched(OrderType::LimitIfTouched, BybitOrderType::Limit, true)]
    fn test_map_order_type(
        #[case] input: OrderType,
        #[case] expected_type: BybitOrderType,
        #[case] expected_conditional: bool,
    ) {
        let (bybit_type, is_conditional) = map_order_type(input).unwrap();
        assert_eq!(bybit_type, expected_type);
        assert_eq!(is_conditional, expected_conditional);
    }

    #[rstest]
    fn test_map_order_type_rejects_trailing_stop() {
        map_order_type(OrderType::TrailingStopMarket).unwrap_err();
    }

    #[rstest]
    #[case::linear("BTCUSDT-LINEAR", true)]
    #[case::inverse("BTCUSD-INVERSE", true)]
    #[case::spot("BTCUSDT-SPOT", false)]
    #[case::option("BTC-30JUN25-100000-C-OPTION", false)]
    fn test_parse_derivative_symbol_filters_product_type(
        #[case] symbol_str: &str,
        #[case] keeps: bool,
    ) {
        let result = BybitExecutionClient::parse_derivative_symbol(symbol_str);
        assert_eq!(result.is_some(), keeps);
    }

    #[rstest]
    fn test_parse_derivative_symbol_rejects_malformed() {
        assert!(BybitExecutionClient::parse_derivative_symbol("not-a-real-symbol").is_none());
    }

    #[rstest]
    #[case::matches_msg("Position mode has not been modified", "110025", true)]
    #[case::matches_code("retCode 110025: noop", "110025", true)]
    #[case::matches_msg_only("Already not been modified", "", true)]
    #[case::wrong_code("retCode 99999: other", "110025", false)]
    #[case::empty_no_modified_msg("retCode 99999", "", false)]
    fn test_is_unchanged_error(#[case] msg: &str, #[case] code: &str, #[case] expected: bool) {
        let err = anyhow::anyhow!("{msg}");
        assert_eq!(
            BybitExecutionClient::is_unchanged_error(&err, code),
            expected
        );
    }

    #[rstest]
    #[case::venue(
        BybitSubmitOrderError::Rejected { reason: "EC_PostOnlyWillTakeLiquidity".to_string() },
        "EC_PostOnlyWillTakeLiquidity"
    )]
    #[case::local_option_grid(
        BybitSubmitOrderError::NotSent {
            reason: "Bybit option price 4.79 must be a multiple of tick size 0.1".to_string()
        },
        "Bybit option price 4.79 must be a multiple of tick size 0.1"
    )]
    fn test_submit_rejection_reason_matches_definitive_failure(
        #[case] error: BybitSubmitOrderError,
        #[case] expected: &str,
    ) {
        let err = anyhow::Error::from(error);

        assert_eq!(submit_rejection_reason(&err), Some(expected));
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_submit_rejection_reason_ignores_post_submit_lookup_failure() {
        let err = anyhow::Error::from(BybitSubmitOrderError::PostSubmitLookup {
            source: anyhow::Error::from(BybitHttpError::BybitError {
                error_code: 110017,
                message: "current position is zero, cannot fix reduce-only order qty".to_string(),
            }),
        })
        .context("Submit order failed");

        assert_eq!(submit_rejection_reason(&err), None);
    }

    #[rstest]
    fn test_submit_rejection_reason_ignores_missing_order_id() {
        let err = anyhow::Error::from(BybitSubmitOrderError::MissingOrderId);

        assert_eq!(submit_rejection_reason(&err), None);
    }

    #[rstest]
    #[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
    fn test_submit_rejection_reason_matches_venue_http_error() {
        let err = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: 110017,
            message: "current position is zero, cannot fix reduce-only order qty".to_string(),
        });

        assert_eq!(
            submit_rejection_reason(&err),
            Some("current position is zero, cannot fix reduce-only order qty"),
        );
    }

    #[rstest]
    fn test_submit_rejection_reason_ignores_ambiguous_http_error() {
        let err = anyhow::Error::from(BybitHttpError::BybitError {
            error_code: 10016,
            message: "rate limit exceeded".to_string(),
        });

        assert_eq!(submit_rejection_reason(&err), None);
    }

    #[rstest]
    #[case::buy(Some(OrderSide::Buy), vec![0, 2])]
    #[case::sell(Some(OrderSide::Sell), vec![1, 3])]
    #[tokio::test]
    async fn test_cancel_all_orders_filters_by_side_and_preserves_owners(
        #[case] order_side: Option<OrderSide>,
        #[case] expected_indices: Vec<usize>,
    ) {
        let (mut client, cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();

        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let other_instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let account_id = client.core.account_id;
        let mut orders = Vec::new();

        for (index, (instrument, owner, side, open)) in [
            (instrument_id, "S-001", OrderSide::Buy, true),
            (instrument_id, "S-001", OrderSide::Sell, true),
            (instrument_id, "S-002", OrderSide::Buy, true),
            (instrument_id, "S-002", OrderSide::Sell, true),
            (other_instrument_id, "S-001", OrderSide::Buy, true),
            (other_instrument_id, "S-002", OrderSide::Sell, true),
            (instrument_id, "S-001", OrderSide::Buy, false),
            (instrument_id, "S-002", OrderSide::Sell, false),
        ]
        .into_iter()
        .enumerate()
        {
            let client_order_id = ClientOrderId::from(format!("O-CANCEL-ALL-{index}"));
            let mut builder = OrderTestBuilder::new(OrderType::Limit);
            let order = builder
                .instrument_id(instrument)
                .client_order_id(client_order_id)
                .strategy_id(StrategyId::from(owner))
                .side(side)
                .quantity(Quantity::from("1"))
                .price(Price::from("10000.00"))
                .build();
            let venue_order_id = VenueOrderId::from(format!("BYBIT-{index}"));
            let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
            cache
                .borrow_mut()
                .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
                .unwrap();
            let order = cache.borrow_mut().update_order(&accepted).unwrap();

            if !open {
                let canceled =
                    TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
                cache.borrow_mut().update_order(&canceled).unwrap();
            }

            orders.push((order, venue_order_id));
        }

        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                order_side,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        // The closed transport rejects the batch, exposing selection and
        // event ownership through the existing failure path.
        let mut actual = Vec::new();

        for _ in &expected_indices {
            let event = rx.try_recv().expect("expected OrderCancelDenied event");
            match event {
                ExecutionEvent::Order(OrderEventAny::CancelDenied(rejected)) => {
                    actual.push((rejected.client_order_id, rejected.strategy_id));
                }
                event => panic!("expected OrderCancelDenied, was {event:?}"),
            }
        }

        let mut expected: Vec<_> = expected_indices
            .iter()
            .map(|&index| {
                let (order, _) = &orders[index];
                (order.client_order_id(), order.strategy_id())
            })
            .collect();

        actual.sort();
        expected.sort();

        assert_eq!(actual, expected);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_all_orders_with_side_and_empty_cache_sends_nothing() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();

        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-001"),
                InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
                Some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert!(rx.try_recv().is_err());
        assert!(client.dispatch_state.pending_requests.is_empty());
    }

    const DOT_SPOT: &str = "DOTUSDT-SPOT.BYBIT";
    const DOT_STOP_CLIENT_ID: &str = "spot-dot-stop";
    const DOT_STOP_VENUE_ID: &str = "spot-dot-venue";

    async fn dot_spot_order_client(
        orders: serde_json::Value,
    ) -> (
        BybitExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut executions: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_executions.json")).unwrap();
        executions["result"]["category"] = "spot".into();
        executions["result"]["list"] = serde_json::json!([]);
        executions["result"]["nextPageCursor"] = "".into();
        let history = orders.clone();
        let router = Router::new()
            .route(
                "/v5/order/realtime",
                get(move || async move { Json(orders) }),
            )
            .route(
                "/v5/order/history",
                get(move || async move { Json(history) }),
            )
            .route(
                "/v5/execution/list",
                get(move || async move { Json(executions) }),
            );
        let (mut client, cache, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Testnet).await;
        client.config.product_types = vec![BybitProductType::Spot];
        cache_dot_spot_instrument(&client);
        (client, cache, server)
    }

    fn cache_dot_spot_instrument(client: &BybitExecutionClient) {
        let response: BybitInstrumentSpotResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_spot_dotusdt.json"))
                .unwrap();
        let ts = UnixNanos::default();
        let instrument = parse_spot_instrument(&response.result.list[0], ts, ts).unwrap();
        assert_eq!(instrument.id(), InstrumentId::from(DOT_SPOT));
        client.http_client.cache_instrument(instrument);
    }

    fn dot_spot_conditional(
        order_type: OrderType,
        account_id: AccountId,
        venue_order_id: VenueOrderId,
    ) -> OrderAny {
        let (price, trigger) = if order_type == OrderType::LimitIfTouched {
            (Price::from("0.52015"), Price::from("0.51980"))
        } else {
            (Price::from("0.50989"), Price::from("0.52001"))
        };

        let mut order = OrderTestBuilder::new(order_type)
            .client_order_id(ClientOrderId::from(DOT_STOP_CLIENT_ID))
            .instrument_id(InstrumentId::from(DOT_SPOT))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0100"))
            .price(price)
            .trigger_price(trigger)
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        order.apply(submitted).unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        order.apply(accepted).unwrap();
        order
    }

    fn dot_spot_order_response() -> serde_json::Value {
        serde_json::from_str(&load_test_json("http_get_order_spot_equal_trigger.json")).unwrap()
    }

    fn dot_spot_order_query() -> GenerateOrderStatusReport {
        GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from(DOT_SPOT)),
            Some(ClientOrderId::from(DOT_STOP_CLIENT_ID)),
            Some(VenueOrderId::from(DOT_STOP_VENUE_ID)),
            None,
            None,
            None,
        )
    }

    fn assert_dot_spot_order_report(
        report: &OrderStatusReport,
        account_id: AccountId,
        order_type: OrderType,
        status: OrderStatus,
        trigger: &str,
        price: &str,
    ) {
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, InstrumentId::from(DOT_SPOT));
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from(DOT_STOP_CLIENT_ID))
        );
        assert_eq!(report.venue_order_id, VenueOrderId::from(DOT_STOP_VENUE_ID));
        assert_eq!(report.order_side, Some(OrderSide::Buy));
        assert_eq!(report.order_type, order_type);
        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert_eq!(report.order_status, status);
        assert_eq!(report.quantity, Quantity::from("0.0100"));
        assert_eq!(report.filled_qty, Quantity::from("0.0000"));
        assert_eq!(report.price, Some(Price::from(price)));
        assert_eq!(report.trigger_price, Some(Price::from(trigger)));
        assert_eq!(report.trigger_type, Some(TriggerType::Default));
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from(1_798_563_099_481_000_000)
        );
        assert_eq!(report.ts_last, UnixNanos::from(1_798_563_231_910_000_000));
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_stop_history_retains_valid_duplicate_of_local_projection(
        #[values(false, true)] fast: bool,
        #[values(false, true)] replace: bool,
        #[values(false, true)] working_fallback: bool,
    ) {
        let mut orders = dot_spot_order_response();
        let primary = &orders["result"]["list"][0];
        let mut valid = primary.clone();
        valid["triggerDirection"] = 2.into();
        valid["triggerPrice"] = "0.51974".into();
        valid["price"] = "0.50824".into();

        if working_fallback {
            valid["orderStatus"] = "PartiallyFilled".into();
            valid["cumExecQty"] = "0.0020".into();
            valid["avgPrice"] = "0.50822".into();
        }
        let mut conflict = valid.clone();
        conflict["orderLinkId"] = "different-client".into();
        let rows = orders["result"]["list"].as_array_mut().unwrap();
        rows.extend([conflict, valid]);

        let (mut client, cache, server) = dot_spot_order_client(orders).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account_id = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue);
        let instrument_id = order.instrument_id();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let single = client
            .generate_order_status_report_task(&dot_spot_order_query())
            .unwrap();
        let bulk_command = GenerateOrderStatusReportsBuilder::default()
            .instrument_id(Some(instrument_id))
            .open_only(false)
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let bulk = client
            .generate_order_status_reports_task(&bulk_command)
            .unwrap();
        tokio::spawn(single.collection).await.unwrap();
        tokio::spawn(bulk.collection).await.unwrap();
        let mut mass = Box::pin(client.generate_mass_status(None));
        assert!(futures_util::poll!(mass.as_mut()).is_pending());

        if replace {
            let replacement = dot_spot_conditional(OrderType::StopLimit, account_id, venue);
            cache
                .borrow_mut()
                .add_order(replacement, None, Some(client.core.client_id), true)
                .unwrap();
        }

        let single = (single.finish)().unwrap().unwrap();
        let bulk = (bulk.finish)().unwrap();
        let mass = mass.await.unwrap().unwrap();
        let [bulk_report] = bulk.as_slice() else {
            panic!("expected one historical order")
        };
        let mass_reports = mass.order_reports();
        assert_eq!(mass_reports.len(), 1);
        assert!(mass.reports_complete());
        let (kind, trigger, price) = if replace {
            (OrderType::LimitIfTouched, "0.51974", "0.50824")
        } else {
            (OrderType::StopLimit, "0.51989", "0.50989")
        };

        for report in [&single, bulk_report, &mass_reports[&venue]] {
            if replace && working_fallback {
                assert_eq!(report.account_id, account_id);
                assert_eq!(report.instrument_id, instrument_id);
                assert_eq!(
                    report.client_order_id,
                    Some(ClientOrderId::from(DOT_STOP_CLIENT_ID))
                );
                assert_eq!(report.venue_order_id, venue);
                assert_eq!(report.order_side, Some(OrderSide::Buy));
                assert_eq!(report.order_type, kind);
                assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
                assert_eq!(report.quantity, Quantity::from("0.0100"));
                assert_eq!(report.filled_qty, Quantity::from("0.0020"));
                assert_eq!(report.price, Some(Price::from(price)));
                assert_eq!(report.trigger_price, Some(Price::from(trigger)));
                assert_eq!(report.avg_px, Some(dec!(0.50822)));
            } else {
                assert_dot_spot_order_report(
                    report,
                    account_id,
                    kind,
                    OrderStatus::Canceled,
                    trigger,
                    price,
                );
            }
        }
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_stop_amended_restart_keeps_verified_terms(
        #[values(false, true)] fast: bool,
        #[values(false, true)] reverted: bool,
        #[values(
            OrderType::StopLimit,
            OrderType::StopMarket,
            OrderType::MarketIfTouched
        )]
        order_type: OrderType,
    ) {
        let market = order_type != OrderType::StopLimit;
        let mut rows = dot_spot_order_response();
        let row = &mut rows["result"]["list"][0];
        row["orderStatus"] = "Untriggered".into();

        if market {
            row["orderType"] = "Market".into();
            row["price"] = "0".into();
        }

        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account_id = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let mut order = dot_spot_conditional(order_type, account_id, venue);
        let cid = order.client_order_id();
        let instrument_id = order.instrument_id();
        let changes = [
            ("0.0112", "0.50872", "0.51974"),
            ("0.0100", "0.50989", "0.52001"),
        ];

        for (i, (quantity, price, trigger)) in changes
            .into_iter()
            .take(1 + usize::from(reverted))
            .enumerate()
        {
            let ts = UnixNanos::from(42 + i as u64);
            let amendment = OrderEventAny::Updated(OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                cid,
                Quantity::from(quantity),
                UUID4::new(),
                ts,
                ts,
                false,
                Some(venue),
                Some(account_id),
                (!market).then(|| Price::from(price)),
                Some(Price::from(trigger)),
                None,
                false,
                None,
            ));
            order.apply(amendment).unwrap();
        }
        let expected_trigger = order.trigger_price();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let mut startup =
            sample_order_status_report(cid, instrument_id, OrderStatus::Accepted, None);
        startup.account_id = account_id;
        startup.venue_order_id = venue;
        startup.order_type = order_type;
        startup.order_side = Some(OrderSide::Buy);
        startup.quantity = Quantity::from("0.0100");
        startup.price = (!market).then(|| Price::from("0.50989"));
        startup.trigger_price = Some(Price::from("0.52001"));
        startup.ts_last = UnixNanos::from(1_798_563_231_909_000_000);
        reconcile_report(&client, &startup);
        let state = &client.dispatch_state;
        assert_eq!(state.order_binding(cid, venue), (Some(venue), Some(cid)));
        let snapshot = state.order_snapshot(cid, venue).unwrap().unwrap();
        assert_eq!(snapshot.ts_venue, reverted.then_some(startup.ts_last));
        assert_eq!(snapshot.trigger_price, expected_trigger);

        if reverted {
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            client.emitter.set_sender(sender);
            let mut stale =
                restored_order_message(BybitOrderStatus::Untriggered, "0.50872", "1798563231908");
            let BybitWsMessage::AccountOrder(ref mut update) = stale else {
                unreachable!()
            };
            let row = &mut update.data[0];
            row.category = BybitProductType::Spot;
            row.symbol = Ustr::from("DOTUSDT");
            row.order_id = venue.inner();
            row.order_link_id = cid.inner();
            row.stop_order_type = BybitStopOrderType::Stop;
            row.trigger_direction = BybitTriggerDirection::None;
            row.order_type = if market {
                BybitOrderType::Market
            } else {
                BybitOrderType::Limit
            };
            row.side = BybitOrderSide::Buy;
            row.qty = "0.0112".into();
            row.last_price_on_created = Ustr::from("0.51989");
            row.trigger_price = "0.51974".into();
            dispatch_restored(&client, &stale);
            let current = state.order_snapshot(cid, venue).unwrap().unwrap();
            assert!(
                events.try_recv().is_err(),
                "stale private amendment produced an event"
            );
            assert!(current.matches_terms(&snapshot));
            assert_eq!(current.ts_venue, snapshot.ts_venue);
        }

        let report = client
            .generate_order_status_report(&dot_spot_order_query())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, venue);
        assert_eq!(report.order_type, order_type);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.price, (!market).then(|| Price::from("0.50989")));
        assert_eq!(report.trigger_price, Some(Price::from("0.51989")));
        assert_eq!(report.quantity, Quantity::from("0.0100"));
        server.abort();
    }

    #[rstest]
    #[case::equal(OrderType::StopLimit, 0, "0.51989", OrderType::StopLimit)]
    #[case::crossed_stop(OrderType::StopLimit, 0, "0.51988", OrderType::StopLimit)]
    #[case::crossed_if_touched(OrderType::LimitIfTouched, 0, "0.51990", OrderType::LimitIfTouched)]
    #[case::explicit_direction(OrderType::StopLimit, 2, "0.51989", OrderType::LimitIfTouched)]
    #[tokio::test]
    async fn test_spot_stop_order_query_preserves_verified_type(
        #[case] cached_type: OrderType,
        #[case] direction: i32,
        #[case] trigger: &str,
        #[case] expected_type: OrderType,
    ) {
        let mut orders = dot_spot_order_response();
        orders["result"]["list"][0]["triggerDirection"] = direction.into();
        orders["result"]["list"][0]["triggerPrice"] = trigger.into();

        let price = if expected_type == OrderType::LimitIfTouched {
            "0.52015"
        } else {
            "0.50989"
        };

        orders["result"]["list"][0]["price"] = price.into();
        let (client, cache, server) = dot_spot_order_client(orders).await;
        let account_id = client.core.account_id;
        let venue_order_id = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(cached_type, account_id, venue_order_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let query = dot_spot_order_query();
        let report = client
            .generate_order_status_report(&query)
            .await
            .unwrap()
            .unwrap();
        assert_dot_spot_order_report(
            &report,
            account_id,
            expected_type,
            OrderStatus::Canceled,
            trigger,
            price,
        );
        server.abort();
    }

    #[rstest]
    #[case::untracked("untracked", "Cannot determine Spot trigger direction")]
    #[case::wrong_account("account", "Cannot determine Spot trigger direction")]
    #[case::wrong_venue("venue", "conflicts with its cached identity")]
    #[case::wrong_link("link", "conflicts with its cached identity")]
    #[case::missing_link("missing link", "conflicts with its cached identity")]
    #[case::wrong_side("side", "conflicts with its cached identity")]
    #[case::wrong_shape("shape", "conflicts with its cached identity")]
    #[case::zero_trigger("zero trigger", "Invalid Spot trigger price 0")]
    #[tokio::test]
    async fn test_spot_stop_order_query_requires_verified_identity(
        #[case] fault: &str,
        #[case] expected_error: &str,
    ) {
        let mut orders = dot_spot_order_response();
        let row = &mut orders["result"]["list"][0];

        match fault {
            "untracked" | "account" => {}
            "zero trigger" => row["triggerPrice"] = "0".into(),
            _ => row["triggerPrice"] = "0.51988".into(),
        }

        match fault {
            "link" => row["orderLinkId"] = "other-spot-client".into(),
            "missing link" => row["orderLinkId"] = "".into(),
            "side" => row["side"] = "Sell".into(),
            "shape" => row["orderType"] = "Market".into(),
            _ => {}
        }

        let (client, cache, server) = dot_spot_order_client(orders).await;

        if fault != "untracked" {
            let account_id = if fault == "account" {
                AccountId::from("BYBIT-OTHER")
            } else {
                client.core.account_id
            };

            let venue_order_id = if fault == "venue" {
                VenueOrderId::from("older-venue")
            } else {
                VenueOrderId::from(DOT_STOP_VENUE_ID)
            };

            let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue_order_id);
            cache
                .borrow_mut()
                .add_order(order, None, Some(client.core.client_id), false)
                .unwrap();
        }

        let query = dot_spot_order_query();
        let error = client
            .generate_order_status_report(&query)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected_error), "{error:#}");
        server.abort();
    }

    #[rstest]
    fn test_spot_stop_order_type_rechecks_current_dispatch_binding() {
        let (client, cache) = test_execution_client();
        let account_id = client.core.account_id;
        let instrument_id = InstrumentId::from(DOT_SPOT);
        let venue_order_id = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue_order_id);
        let client_order_id = order.client_order_id();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        let state = &client.dispatch_state;
        let identities = SpotOrderIdentities::for_order(
            &client.core,
            &client.dispatch_state,
            Some(BybitProductType::Spot),
            Some(client_order_id),
            Some(venue_order_id),
        );
        let mut report = sample_order_status_report(
            client_order_id,
            instrument_id,
            OrderStatus::Triggered,
            None,
        );
        report.account_id = account_id;
        report.venue_order_id = venue_order_id;
        report.order_side = Some(OrderSide::Buy);
        report.order_type = OrderType::StopLimit;
        reconcile_report(&client, &report);
        let mut orders = dot_spot_order_response();
        let raw: BybitOrder = serde_json::from_value(orders["result"]["list"][0].take()).unwrap();
        assert_eq!(
            identities
                .resolve_tracked(state, &raw, account_id, instrument_id)
                .unwrap(),
            Some(OrderType::StopLimit)
        );

        let replacement_id = VenueOrderId::from("replacement-venue");
        record_venue_order_id(client_order_id, replacement_id, state);
        let error = identities
            .resolve_tracked(state, &raw, account_id, instrument_id)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Bybit Spot order spot-dot-venue no longer matches its tracked identity",
        );
    }

    #[rstest]
    #[case::replaced("spot-dot-venue")]
    #[case::remapped("replacement-venue")]
    #[tokio::test]
    async fn test_spot_stop_order_query_rechecks_identity_after_collection(
        #[case] replacement: &str,
    ) {
        let (client, cache, server) = dot_spot_order_client(dot_spot_order_response()).await;
        let account_id = client.core.account_id;
        let venue_order_id = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue_order_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let query = dot_spot_order_query();
        let task = client.generate_order_status_report_task(&query).unwrap();

        tokio::spawn(task.collection).await.unwrap();
        let replacement = dot_spot_conditional(
            OrderType::StopLimit,
            account_id,
            VenueOrderId::from(replacement),
        );
        cache
            .borrow_mut()
            .add_order(replacement, None, Some(client.core.client_id), true)
            .unwrap();

        let error = (task.finish)().unwrap_err();
        assert_eq!(
            error.to_string(),
            "Bybit Spot order spot-dot-venue no longer matches its cached identity"
        );
        server.abort();
    }

    #[rstest]
    #[case::binding_conflict("Untriggered", "0.52001", true)]
    #[case::other_equal_trigger("Untriggered", "0.51989", true)]
    #[case::other_history_on_miss("Cancelled", "0.51989", false)]
    #[tokio::test]
    async fn test_spot_stop_single_report_ignores_unrelated_rows(
        #[case] other_status: &str,
        #[case] other_trigger: &str,
        #[case] target_present: bool,
    ) {
        let mut orders = dot_spot_order_response();
        let mut unrelated = orders["result"]["list"][0].clone();
        unrelated["orderLinkId"] = "other-spot-client".into();
        unrelated["orderId"] = "other-wire-venue".into();
        unrelated["orderStatus"] = other_status.into();
        unrelated["triggerPrice"] = other_trigger.into();
        let rows = orders["result"]["list"].as_array_mut().unwrap();
        if !target_present {
            rows.clear();
        }

        rows.push(unrelated);
        let (client, cache, server) = dot_spot_order_client(orders).await;
        let account = client.core.account_id;

        let target = dot_spot_conditional(
            OrderType::StopLimit,
            account,
            VenueOrderId::from(DOT_STOP_VENUE_ID),
        );
        let unrelated_id = ClientOrderId::from("other-spot-client");
        let unrelated = dot_spot_conditional(
            OrderType::StopLimit,
            account,
            VenueOrderId::from("other-local-venue"),
        );
        let unrelated = OrderAny::from_events(
            unrelated
                .events()
                .into_iter()
                .cloned()
                .map(|event| event.with_client_order_id(unrelated_id))
                .collect(),
        )
        .unwrap();

        for order in [Some(unrelated), target_present.then_some(target)]
            .into_iter()
            .flatten()
        {
            cache
                .borrow_mut()
                .add_order(order, None, Some(client.core.client_id), false)
                .unwrap();
        }

        let report = client
            .generate_order_status_report(&dot_spot_order_query())
            .await
            .unwrap();

        if target_present {
            assert_dot_spot_order_report(
                &report.unwrap(),
                account,
                OrderType::StopLimit,
                OrderStatus::Canceled,
                "0.51989",
                "0.50989",
            );
        } else {
            assert_eq!(report, None);
        }

        server.abort();
    }

    #[rstest]
    #[case::rest_lags_closed_cache(true)]
    #[case::cache_closes_during_collection(false)]
    #[tokio::test]
    async fn test_spot_stop_bulk_report_does_not_fail_on_concurrent_closure(
        #[case] close_before_collection: bool,
    ) {
        let mut orders = dot_spot_order_response();
        let row = &mut orders["result"]["list"][0];
        row["orderStatus"] = "Untriggered".into();
        row["triggerPrice"] = "0.52001".into();
        let (client, cache, server) = dot_spot_order_client(orders).await;
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let canceled = TestOrderEventStubs::canceled(&order, account, Some(venue));
        let client_order_id = order.client_order_id();
        let instrument_id = order.instrument_id();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        if close_before_collection {
            cache.borrow_mut().update_order(&canceled).unwrap();
        }

        let command = GenerateOrderStatusReportsBuilder::default()
            .instrument_id(Some(instrument_id))
            .open_only(true)
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let task = client.generate_order_status_reports_task(&command).unwrap();

        tokio::spawn(task.collection).await.unwrap();

        if !close_before_collection {
            cache.borrow_mut().update_order(&canceled).unwrap();
        }

        let reports = (task.finish)().unwrap();

        let [report] = reports.as_slice() else {
            panic!("expected the single Spot order report");
        };

        assert_dot_spot_order_report(
            report,
            account,
            OrderType::StopLimit,
            OrderStatus::Accepted,
            "0.52001",
            "0.50989",
        );
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().status(),
            OrderStatus::Canceled,
        );
        assert!(
            !client
                .dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );
        server.abort();
    }

    #[rstest]
    #[case::working(
        "Untriggered",
        "0.51989",
        OrderStatus::Accepted,
        ("0.0000", "0.0112", false),
        true
    )]
    #[case::working_ambiguous("Untriggered", "0.52001", OrderStatus::Accepted, ("0.0000", "0.0112", false), true)]
    #[case::partial(
        "PartiallyFilled",
        "0.52003",
        OrderStatus::PartiallyFilled,
        ("0.0030", "0.0112", false),
        true
    )]
    #[case::partial_at_confirmed_qty(
        "PartiallyFilled",
        "0.51989",
        OrderStatus::PartiallyFilled,
        ("0.0090", "0.0090", false),
        false
    )]
    #[case::partial_later_amendment(
        "PartiallyFilled",
        "0.51989",
        OrderStatus::PartiallyFilled,
        ("0.0116", "0.0112", true),
        false
    )]
    #[case::filled(
        "Filled",
        "0.51989",
        OrderStatus::Filled,
        ("0.0100", "0.0112", false),
        false
    )]
    #[case::later_report_with_same_terms(
        "Untriggered",
        "0.51989",
        OrderStatus::Accepted,
        ("0.0000", "0.0112", true),
        false
    )]
    #[case::historical(
        "Cancelled",
        "0.51989",
        OrderStatus::Canceled,
        ("0.0000", "0.0112", false),
        true
    )]
    #[case::historical_ambiguous("Cancelled", "0.52001", OrderStatus::Canceled, ("0.0000", "0.0112", false), true)]
    #[tokio::test]
    async fn test_spot_stop_bulk_reports_recheck_terms_after_terminal_cleanup(
        #[case] wire_status: &str,
        #[case] base_price: &str,
        #[case] order_status: OrderStatus,
        #[case] terms: (&str, &str, bool),
        #[case] expects_confirmed_terms: bool,
        #[values(false, true)] fast: bool,
    ) {
        let (filled_qty, amended_qty, later_report) = terms;
        let later_partial = later_report && order_status == OrderStatus::PartiallyFilled;
        let (wire_qty, wire_price, wire_trigger) = if later_partial {
            ("0.0120", "0.50977", "0.52003")
        } else {
            ("0.0100", "0.50989", "0.52001")
        };

        let updated_ms: u64 = if later_report {
            1_798_563_231_912
        } else {
            1_798_563_231_910
        };

        let mut rows = dot_spot_order_response();
        let raw = &mut rows["result"]["list"][0];
        raw["orderStatus"] = wire_status.into();
        raw["basePrice"] = base_price.into();
        raw["qty"] = wire_qty.into();
        raw["price"] = wire_price.into();
        raw["triggerPrice"] = wire_trigger.into();
        raw["updatedTime"] = updated_ms.to_string().into();
        raw["cumExecQty"] = filled_qty.into();
        let filled_qty = Quantity::from(filled_qty);
        let avg_px = filled_qty.is_positive().then_some(dec!(0.50900));
        raw["avgPrice"] = avg_px.unwrap_or_default().to_string().into();

        let mut other = dot_spot_order_response()["result"]["list"][0].clone();
        other["orderLinkId"] = "other-spot-client".into();
        other["orderId"] = "other-spot-venue".into();
        other["orderStatus"] = "Untriggered".into();
        other["triggerDirection"] = 1.into();
        rows["result"]["list"].as_array_mut().unwrap().push(other);

        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let mut order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let cid = order.client_order_id();
        let instrument_id = order.instrument_id();
        let instrument = client
            .http_client
            .get_instrument(&instrument_id.symbol.inner())
            .unwrap();

        if order_status == OrderStatus::PartiallyFilled && expects_confirmed_terms {
            let fill = TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(TradeId::from("dot-partial")),
                None,
                Some(Price::from("0.50900")),
                Some(filled_qty),
                None,
                None,
                None,
                Some(account),
            );
            order.apply(fill).unwrap();
        }

        let canceled = TestOrderEventStubs::canceled(&order, account, Some(venue));
        let amended_qty = Quantity::from(amended_qty);
        let amended_price = Some(Price::from("0.50872"));
        let amended_trigger = Some(Price::from("0.52002"));
        let ts = UnixNanos::from(42);
        let amended = OrderEventAny::Updated(OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            instrument_id,
            cid,
            amended_qty,
            UUID4::new(),
            ts,
            ts,
            false,
            Some(venue),
            Some(account),
            amended_price,
            amended_trigger,
            None,
            false,
            None,
        ));
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        let mut working =
            sample_order_status_report(cid, instrument_id, OrderStatus::Accepted, None);
        working.account_id = account;
        working.venue_order_id = venue;
        working.order_type = OrderType::StopLimit;
        working.order_side = Some(OrderSide::Buy);
        working.quantity = Quantity::from("0.0100");
        working.price = Some(Price::from("0.50989"));
        working.trigger_price = Some(Price::from("0.52001"));
        working.ts_last = UnixNanos::from(1_798_563_231_911_000_000);
        reconcile_report(&client, &working);

        let command = GenerateOrderStatusReportsBuilder::default()
            .instrument_id(Some(instrument_id))
            .open_only(false)
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let task = client.generate_order_status_reports_task(&command).unwrap();

        tokio::spawn(task.collection).await.unwrap();

        let mut mass_status = order_status
            .is_closed()
            .then(|| Box::pin(client.generate_mass_status(None)));

        if let Some(mass_status) = &mut mass_status {
            assert!(futures_util::poll!(mass_status).is_pending());
        }

        cache.borrow_mut().update_order(&amended).unwrap();
        let closed = cache.borrow_mut().update_order(&canceled).unwrap();
        let state = &client.dispatch_state;

        {
            let _guard = state.lock_order_lifecycle();
            cleanup_terminal(cid, state);
        }

        let result = (task.finish)();
        assert_eq!(closed.status(), OrderStatus::Canceled);
        assert_eq!(closed.quantity(), amended_qty);
        assert_eq!(closed.price(), amended_price);
        assert_eq!(closed.trigger_price(), amended_trigger);
        assert_eq!(state.order_binding(cid, venue), (None, None));
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.order_snapshots.contains_key(&cid));

        let reports = result.unwrap();
        assert_eq!(reports.len(), 2);
        let other_venue = VenueOrderId::from("other-spot-venue");
        let other = reports
            .iter()
            .find(|report| report.venue_order_id == other_venue)
            .unwrap();
        assert_eq!(
            other.client_order_id,
            Some(ClientOrderId::from("other-spot-client"))
        );
        assert_eq!(other.account_id, account);
        assert_eq!(other.instrument_id, instrument_id);
        assert_eq!(other.order_side, Some(OrderSide::Buy));
        assert_eq!(other.order_type, OrderType::StopLimit);
        assert_eq!(other.order_status, OrderStatus::Accepted);
        assert_eq!(other.quantity, Quantity::from("0.0100"));
        assert_eq!(other.filled_qty, Quantity::from("0.0000"));
        assert_eq!(other.price, Some(Price::from("0.50989")));
        assert_eq!(other.trigger_price, Some(Price::from("0.51989")));

        let report = reports
            .iter()
            .find(|report| report.venue_order_id == venue)
            .unwrap();
        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.account_id, account);
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.order_side, Some(OrderSide::Buy));
        assert_eq!(report.order_status, order_status);
        assert_eq!(report.filled_qty, filled_qty);
        assert_eq!(report.avg_px, avg_px);
        assert_eq!(report.ts_last, UnixNanos::from(updated_ms * 1_000_000));

        if expects_confirmed_terms {
            assert_eq!(report.quantity, amended_qty);
            assert_eq!(report.price, None);
            assert_eq!(report.trigger_price, None);
            assert_eq!(
                reconcile_order_report(&closed, report, Some(&instrument), report.ts_init),
                None
            );
        } else {
            assert_eq!(report.quantity, Quantity::from(wire_qty));
            assert_eq!(report.price, later_report.then(|| Price::from(wire_price)));
            assert_eq!(
                report.trigger_price,
                later_report.then(|| Price::from(wire_trigger))
            );
        }

        if let Some(mass_status) = mass_status {
            let mass_status = mass_status.await.unwrap().unwrap();
            let reports = mass_status.order_reports();
            assert!(mass_status.reports_complete());
            assert_eq!(reports.len(), 2);
            assert_eq!(reports[&venue].order_type, OrderType::StopLimit);
            let other = &reports[&VenueOrderId::from("other-spot-venue")];
            assert_eq!(other.order_status, OrderStatus::Accepted);
            assert_eq!(other.trigger_price, Some(Price::from("0.51989")));
        }

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_stop_mass_status_restores_known_equal_trigger(
        #[values(false, true)] fast: bool,
    ) {
        let mut orders = dot_spot_order_response();
        orders["result"]["list"][0]["orderStatus"] = "New".into();
        orders["result"]["list"][0]["rejectReason"] = "EC_NoError".into();
        let (mut client, cache, server) = dot_spot_order_client(orders).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account_id = client.core.account_id;
        let venue_order_id = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue_order_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        let reports = mass.order_reports();
        assert_eq!(reports.len(), 1);
        assert_dot_spot_order_report(
            &reports[&venue_order_id],
            account_id,
            OrderType::StopLimit,
            OrderStatus::Triggered,
            "0.51989",
            "0.50989",
        );
        let command = GenerateOrderStatusReportsBuilder::default()
            .instrument_id(Some(InstrumentId::from(DOT_SPOT)))
            .open_only(true)
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let bulk = client
            .generate_order_status_reports(&command)
            .await
            .unwrap();

        let [bulk_report] = bulk.as_slice() else {
            panic!("expected one Spot order in the bulk report");
        };

        assert_dot_spot_order_report(
            bulk_report,
            account_id,
            OrderType::StopLimit,
            OrderStatus::Triggered,
            "0.51989",
            "0.50989",
        );
        let client_order_id = ClientOrderId::from(DOT_STOP_CLIENT_ID);
        let state = &client.dispatch_state;
        assert_eq!(
            state
                .order_identities
                .get(&client_order_id)
                .unwrap()
                .order_type,
            OrderType::StopLimit
        );
        assert_eq!(
            *state.order_venue_ids.get(&client_order_id).unwrap(),
            venue_order_id
        );
        assert!(state.triggered_orders.contains(&client_order_id));

        let order = client.core.get_order(&client_order_id).unwrap();
        let earlier_amendment = OrderEventAny::Updated(OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            client_order_id,
            order.quantity(),
            UUID4::new(),
            bulk_report.ts_last,
            bulk_report.ts_init,
            true,
            Some(venue_order_id),
            Some(account_id),
            order.price(),
            Some(Price::from("0.51989")),
            None,
            false,
            None,
        ));
        cache.borrow_mut().update_order(&earlier_amendment).unwrap();

        let stale = client
            .generate_order_status_report_task(&dot_spot_order_query())
            .unwrap();

        tokio::spawn(stale.collection).await.unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        let mut message = restored_order_message(BybitOrderStatus::New, "0.50989", "1798563231911");

        let BybitWsMessage::AccountOrder(ref mut update) = message else {
            unreachable!()
        };

        let row = &mut update.data[0];
        row.category = BybitProductType::Spot;
        row.symbol = Ustr::from("DOTUSDT");
        row.order_id = Ustr::from(DOT_STOP_VENUE_ID);
        row.order_link_id = Ustr::from(DOT_STOP_CLIENT_ID);
        row.stop_order_type = BybitStopOrderType::Stop;
        row.trigger_direction = BybitTriggerDirection::None;
        row.order_type = BybitOrderType::Limit;
        row.side = BybitOrderSide::Buy;
        row.qty = "0.0100".into();
        row.last_price_on_created = Ustr::from("0.51989");
        row.trigger_price = "0.51988".into();
        dispatch_restored(&client, &message);

        let ExecutionEvent::Order(OrderEventAny::Updated(event)) = events.try_recv().unwrap()
        else {
            panic!("expected an amend on the tracked order")
        };

        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.venue_order_id, Some(venue_order_id));
        assert_eq!(event.account_id, Some(account_id));
        assert_eq!(event.instrument_id, InstrumentId::from(DOT_SPOT));
        assert_eq!(event.quantity, Quantity::from("0.0100"));
        assert_eq!(event.price, Some(Price::from("0.50989")));
        assert_eq!(event.trigger_price, Some(Price::from("0.51988")));
        let older = (stale.finish)().unwrap().unwrap();
        assert_eq!(older.venue_order_id, venue_order_id);
        assert_eq!(older.order_type, OrderType::StopLimit);
        assert_eq!(older.trigger_price, None);
        assert_eq!(older.price, None);
        assert_eq!(older.quantity, Quantity::from("0.0100"));

        let command = QueryOrder::new(
            order.trader_id(),
            Some(client.core.client_id),
            order.strategy_id(),
            order.instrument_id(),
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        client.query_order(command).unwrap();
        wait_for_spawned_tasks(&client).await;
        let ExecutionEvent::Report(ExecutionReport::Order(queried)) = events.try_recv().unwrap()
        else {
            panic!("expected the delayed query to preserve the queued amendment");
        };
        assert_eq!(queried.client_order_id, Some(client_order_id));
        assert_eq!(queried.venue_order_id, venue_order_id);
        assert_eq!(queried.order_type, OrderType::StopLimit);
        assert_eq!(queried.order_status, OrderStatus::Triggered);
        assert_eq!(queried.trigger_price, None);
        assert_eq!(queried.price, None);
        assert_eq!(queried.quantity, Quantity::from("0.0100"));
        assert!(events.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case::confirmed_equal("0.51989", "0.51989")]
    #[case::confirmed_crossed("0.51988", "0.51988")]
    #[case::lost_second_amendment_at_equal_trigger("0.52002", "0.51989")]
    #[case::lost_second_amendment_with_crossed_trigger("0.52002", "0.51988")]
    #[tokio::test]
    async fn test_spot_stop_cold_start_preserves_type_and_later_amended_terms(
        #[case] confirmed_trigger: &str,
        #[case] venue_trigger: &str,
        #[values(false, true)] fast: bool,
    ) {
        let mut rows = dot_spot_order_response();
        rows["result"]["list"][0]["orderStatus"] = "Untriggered".into();
        rows["result"]["list"][0]["triggerPrice"] = venue_trigger.into();
        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let mut order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let time = UnixNanos::from(42);

        let event = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.quantity(),
            UUID4::new(),
            time,
            time,
            false,
            Some(venue),
            Some(account),
            order.price(),
            Some(Price::from(confirmed_trigger)),
            None,
            false,
            None,
        );

        order.apply(OrderEventAny::Updated(event)).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        assert!(client.dispatch_state.order_snapshots.is_empty());

        let mass = client.generate_mass_status(None).await;
        let probe = client
            .generate_order_status_report(&dot_spot_order_query())
            .await;

        let reports = mass.unwrap().unwrap().order_reports();
        assert_eq!(reports.len(), 1);

        for report in [&reports[&venue], &probe.unwrap().unwrap()] {
            assert_dot_spot_order_report(
                report,
                account,
                OrderType::StopLimit,
                OrderStatus::Accepted,
                venue_trigger,
                "0.50989",
            );
        }

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
        engine.reconcile_order_with_fills(&reports[&venue], &[]);
        let order = cache
            .borrow()
            .try_order_owned(&ClientOrderId::from(DOT_STOP_CLIENT_ID))
            .unwrap();
        assert_eq!(order.order_type(), OrderType::StopLimit);
        assert_eq!(order.trigger_price(), Some(Price::from(venue_trigger)));

        server.abort();
    }

    #[rstest]
    #[case::older_venue_report(true, "1798563231910", true)]
    #[case::newer_venue_report(true, "1798563231912", false)]
    #[case::local_timestamp(false, "1798563231910", false)]
    #[tokio::test]
    async fn test_spot_stop_cold_start_uses_report_backed_amendment_time(
        #[case] reconciliation: bool,
        #[case] report_time: &str,
        #[case] stale: bool,
        #[values(false, true)] fast: bool,
    ) {
        let mut rows = dot_spot_order_response();
        let row = &mut rows["result"]["list"][0];
        row["orderStatus"] = "Untriggered".into();
        row["updatedTime"] = report_time.into();
        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let mut order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let cid = order.client_order_id();
        let instrument_id = order.instrument_id();
        let quantity = Quantity::from("0.0112");
        let price = Some(Price::from("0.50872"));
        let trigger = Some(Price::from("0.52002"));
        let amendment = OrderEventAny::Updated(OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            instrument_id,
            cid,
            quantity,
            UUID4::new(),
            UnixNanos::from(1_798_563_231_911_000_000),
            UnixNanos::from(42),
            reconciliation,
            Some(venue),
            Some(account),
            price,
            trigger,
            None,
            false,
            None,
        ));
        order.apply(amendment).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        assert!(client.dispatch_state.order_snapshots.is_empty());

        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        let reports = mass.order_reports();
        assert_eq!(reports.len(), 1);
        let report = &reports[&venue];
        let point = client
            .generate_order_status_report(&dot_spot_order_query())
            .await
            .unwrap()
            .unwrap();

        for report in [report, &point] {
            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.venue_order_id, venue);
            assert_eq!(report.order_type, OrderType::StopLimit);
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert_eq!(
                report.quantity,
                if stale {
                    quantity
                } else {
                    Quantity::from("0.0100")
                }
            );
            assert_eq!(report.price, (!stale).then(|| Price::from("0.50989")));
            assert_eq!(
                report.trigger_price,
                (!stale).then(|| Price::from("0.51989"))
            );
        }

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
        engine.reconcile_order_with_fills(report, &[]);
        let order = cache.borrow().try_order_owned(&cid).unwrap();
        assert_eq!(order.order_type(), OrderType::StopLimit);
        assert_eq!(
            order.trigger_price(),
            if stale {
                trigger
            } else {
                Some(Price::from("0.51989"))
            }
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_stop_cold_start_keeps_filled_quote_order_base_quantity(
        #[values(false, true)] fast: bool,
        #[values(OrderType::StopMarket, OrderType::MarketIfTouched)] order_type: OrderType,
    ) {
        let mut rows = dot_spot_order_response();
        let row = &mut rows["result"]["list"][0];
        row["orderStatus"] = "Filled".into();
        row["orderType"] = "Market".into();
        row["marketUnit"] = "quoteCoin".into();
        row["price"] = "0".into();
        row["qty"] = "5.1000".into();
        row["cumExecQty"] = "0.0102".into();
        row["avgPrice"] = "0.51971".into();

        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let instrument_id = InstrumentId::from(DOT_SPOT);
        let cid = ClientOrderId::from(DOT_STOP_CLIENT_ID);
        let mut order = OrderTestBuilder::new(order_type)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("5.0000"))
            .quote_quantity(true)
            .trigger_price(Price::from("0.52001"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, venue))
            .unwrap();
        let ts = UnixNanos::from(42);
        let amendment = OrderEventAny::Updated(OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            instrument_id,
            cid,
            Quantity::from("5.1000"),
            UUID4::new(),
            ts,
            ts,
            false,
            Some(venue),
            Some(account),
            None,
            Some(Price::from("0.51989")),
            None,
            true,
            None,
        ));
        order.apply(amendment).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        assert!(client.dispatch_state.order_snapshots.is_empty());

        let point = client
            .generate_order_status_report(&dot_spot_order_query())
            .await
            .unwrap()
            .unwrap();
        let command = GenerateOrderStatusReportsBuilder::default()
            .instrument_id(Some(instrument_id))
            .open_only(false)
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let bulk = client
            .generate_order_status_reports(&command)
            .await
            .unwrap();
        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        let [bulk_report] = bulk.as_slice() else {
            panic!("expected one filled quote stop")
        };
        assert!(mass.reports_complete());
        let reports = mass.order_reports();
        assert_eq!(reports.len(), 1);

        for report in [&point, bulk_report, &reports[&venue]] {
            assert_eq!(report.account_id, account);
            assert_eq!(report.venue_order_id, venue);
            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.order_side, Some(OrderSide::Buy));
            assert_eq!(report.order_type, order_type);
            assert_eq!(report.order_status, OrderStatus::Filled);
            assert_eq!(report.quantity, Quantity::from("0.0102"));
            assert_eq!(report.filled_qty, Quantity::from("0.0102"));
            assert_eq!(report.price, None);
            assert_eq!(report.trigger_price, Some(Price::from("0.51989")));
            assert_eq!(report.avg_px, Some(dec!(0.51971)));
        }
        server.abort();
    }

    #[tokio::test]
    async fn test_spot_stop_finalization_keeps_current_dispatch_binding() {
        let mut rows = dot_spot_order_response();
        rows["result"]["list"][0]["orderStatus"] = "Untriggered".into();
        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(true));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let client_order_id = order.client_order_id();
        let mut report = sample_order_status_report(
            client_order_id,
            order.instrument_id(),
            OrderStatus::Accepted,
            None,
        );
        report.account_id = account;
        report.venue_order_id = venue;
        report.order_type = OrderType::StopLimit;
        report.order_side = Some(OrderSide::Buy);
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        reconcile_report(&client, &report);

        let task = client
            .generate_order_status_report_task(&dot_spot_order_query())
            .unwrap();

        tokio::spawn(task.collection).await.unwrap();
        let replacement = VenueOrderId::from("spot-dot-remapped");
        let state = &client.dispatch_state;
        record_venue_order_id(client_order_id, replacement, state);

        let finish_error = (task.finish)().unwrap_err();
        let write_error = super::cache_reconciliation_order_identity(
            account,
            Some(&client.core),
            state,
            &report,
            true,
            &client.http_client.instruments_cache.load(),
            &client.emitter,
        )
        .unwrap_err();
        let conflict = "Bybit Spot order spot-dot-venue no longer matches its tracked identity";
        assert_eq!(finish_error.to_string(), conflict);
        assert_eq!(write_error.to_string(), conflict);
        assert_eq!(
            state.order_binding(client_order_id, replacement),
            (Some(replacement), Some(client_order_id))
        );
        server.abort();
    }

    #[rstest]
    #[case::stop_limit(OrderType::StopLimit, "Limit", "0.52001")]
    #[case::stop_market(OrderType::StopMarket, "Market", "0.52001")]
    #[case::market_if_touched(OrderType::MarketIfTouched, "Market", "0.51988")]
    #[tokio::test]
    async fn test_spot_stop_submitted_restoration_binds_confirmed_acceptance(
        #[case] order_type: OrderType,
        #[case] wire_type: &str,
        #[case] trigger: &str,
    ) {
        let mut orders = dot_spot_order_response();
        let row = &mut orders["result"]["list"][0];
        row["orderStatus"] = "Untriggered".into();
        row["triggerPrice"] = trigger.into();
        row["orderType"] = wire_type.into();

        if wire_type == "Market" {
            row["price"] = "0".into();
        }

        let (mut client, cache, server) = dot_spot_order_client(orders).await;
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(order_type, account, venue);
        let order =
            OrderAny::from_events(order.events().into_iter().take(2).cloned().collect()).unwrap();
        let client_order_id = order.client_order_id();
        let instrument_id = order.instrument_id();
        let topic = get_event_order_topic(order.strategy_id());
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client.core.client_id), false)
            .unwrap();
        client.subscribe_order_events();

        let report = client
            .generate_order_status_report(&dot_spot_order_query())
            .await
            .unwrap()
            .unwrap();
        let state = &client.dispatch_state;
        assert_eq!(state.order_binding(client_order_id, venue), (None, None));

        let accepted = reconcile_order_report(&order, &report, None, report.ts_init).unwrap();
        assert!(matches!(&accepted, OrderEventAny::Accepted(event) if event.reconciliation));
        cache.borrow_mut().update_order(&accepted).unwrap();
        msgbus::publish_order_event(topic, &accepted);

        let scoped = SpotOrderIdentities::for_order(
            &client.core,
            &client.dispatch_state,
            Some(BybitProductType::Spot),
            Some(client_order_id),
            Some(venue),
        );
        let mut orders = dot_spot_order_response();
        orders["result"]["list"][0]["orderType"] = wire_type.into();
        let raw = serde_json::from_value(orders["result"]["list"][0].take()).unwrap();
        assert_eq!(
            state.order_binding(client_order_id, venue),
            (Some(venue), Some(client_order_id))
        );
        assert_eq!(
            scoped
                .resolve_tracked(state, &raw, account, instrument_id)
                .unwrap(),
            Some(order_type)
        );
        assert_eq!(
            state.emitted_accepted.contains(&client_order_id),
            order_type == OrderType::StopLimit
        );
        assert!(!state.triggered_orders.contains(&client_order_id));

        let mut newer = report.clone();
        newer.ts_last = UnixNanos::from(report.ts_last.as_u64() + 1_000_000);
        newer.trigger_price = Some(Price::from("0.52100"));
        let accepted_order = client.core.get_order(&client_order_id).unwrap();
        let updated = reconcile_order_report(&accepted_order, &newer, None, newer.ts_init).unwrap();
        assert!(matches!(&updated, OrderEventAny::Updated(event) if event.reconciliation));
        cache.borrow_mut().update_order(&updated).unwrap();
        msgbus::publish_order_event(topic, &updated);

        let mut older = report;
        assert!(state.discard_older_report_terms(&mut older).unwrap());
        assert_eq!(older.trigger_price, None);
        assert_eq!(
            state
                .order_snapshots
                .get(&client_order_id)
                .unwrap()
                .ts_trigger_price,
            Some(newer.ts_last)
        );
        assert_eq!(
            state.emitted_accepted.contains(&client_order_id),
            order_type == OrderType::StopLimit
        );
        assert!(!state.triggered_orders.contains(&client_order_id));

        client.unsubscribe_order_events();
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_stop_exact_cancel_confirms_known_equal_trigger() {
        use serde_json::json;

        let (sends, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let orders = Arc::new(Mutex::new(dot_spot_order_response()));
        let realtime = Arc::clone(&orders);
        let router = Router::new()
            .route(
                "/v5/order/realtime",
                get(move || async move { Json(realtime.lock().unwrap().clone()) }),
            )
            .route(
                "/v5/order/cancel",
                post(move |Json(body): Json<serde_json::Value>| async move {
                    sends.send(body).unwrap();
                    Json(json!({
                        "retCode": 0, "retMsg": "OK",
                        "result": {"orderId": DOT_STOP_VENUE_ID, "orderLinkId": DOT_STOP_CLIENT_ID}
                    }))
                }),
            );

        let (mut client, cache, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        cache_dot_spot_instrument(&client);
        let account_id = client.core.account_id;
        let venue_order_id = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue_order_id);
        let client_order_id = order.client_order_id();
        let instrument_id = order.instrument_id();
        let strategy_id = order.strategy_id();
        let trader_id = order.trader_id();

        let cancel = CancelOrder::new(
            trader_id,
            Some(client.core.client_id),
            strategy_id,
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        let mut active = sample_order_status_report(
            client_order_id,
            instrument_id,
            OrderStatus::Triggered,
            None,
        );
        active.venue_order_id = venue_order_id;
        active.account_id = account_id;
        active.order_type = OrderType::StopLimit;
        active.order_side = Some(OrderSide::Buy);
        reconcile_report(&client, &active);

        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        client.cancel_order(cancel).unwrap();

        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();

        let ExecutionEvent::Order(OrderEventAny::Canceled(event)) = event else {
            panic!("expected the exact cancellation, received {event:?}");
        };

        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.venue_order_id, Some(venue_order_id));
        assert_eq!(event.account_id, Some(account_id));
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.strategy_id, strategy_id);
        assert_eq!(event.ts_event, UnixNanos::from(1_798_563_231_910_000_000));
        assert_eq!(
            requests.try_recv().unwrap(),
            json!({
                "category": "spot", "symbol": "DOTUSDT", "orderId": DOT_STOP_VENUE_ID
            })
        );
        assert!(events.try_recv().is_err());
        assert!(requests.try_recv().is_err());

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(event))
            .unwrap();
        orders.lock().unwrap()["result"]["list"][0]["triggerPrice"] = "0.52001".into();
        client
            .query_order(QueryOrder::new(
                trader_id,
                Some(client.core.client_id),
                strategy_id,
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = events.try_recv().unwrap()
        else {
            panic!("expected a terminal report after dispatch cleanup");
        };

        assert_dot_spot_order_report(
            &report,
            account_id,
            OrderType::StopLimit,
            OrderStatus::Canceled,
            "0.52001",
            "0.50989",
        );
        assert!(events.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case::equal("bound")]
    #[case::newer_terms("amended")]
    #[case::partial_at_confirmed_qty("partially filled")]
    #[case::absent_binding("absent")]
    #[case::conflicting_client_alias("client conflict")]
    #[case::conflicting_venue_alias("venue conflict")]
    #[tokio::test]
    async fn test_spot_stop_query_order_command_requires_current_binding(
        #[case] binding: &str,
        #[values(false, true)] fast: bool,
    ) {
        let mut rows = dot_spot_order_response();
        let partial = binding == "partially filled";
        let raw = &mut rows["result"]["list"][0];
        match binding {
            "amended" => raw["orderStatus"] = "New".into(),
            "partially filled" => {
                raw["orderStatus"] = "PartiallyFilled".into();
                raw["cumExecQty"] = "0.0080".into();
            }
            _ => {}
        }

        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account_id = client.core.account_id;
        let venue_order_id = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account_id, venue_order_id);
        let client_order_id = order.client_order_id();
        let instrument_id = order.instrument_id();

        let command = QueryOrder::new(
            order.trader_id(),
            Some(client.core.client_id),
            order.strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();

        let state = &client.dispatch_state;

        if binding != "absent" {
            let mut active = sample_order_status_report(
                client_order_id,
                instrument_id,
                OrderStatus::Triggered,
                None,
            );
            active.account_id = account_id;
            active.venue_order_id = venue_order_id;
            active.order_type = OrderType::StopLimit;
            active.order_side = Some(OrderSide::Buy);

            let active_qty = if partial { "0.0080" } else { "0.0112" };
            active.quantity = Quantity::from(active_qty);
            active.price = Some(Price::from("0.50872"));
            active.trigger_price = Some(Price::from("0.52002"));
            active.ts_last = UnixNanos::from(1_798_563_231_911_000_000);
            reconcile_report(&client, &active);
        }

        if binding == "client conflict" {
            let other = VenueOrderId::from("other-spot-venue");
            record_venue_order_id(client_order_id, other, state);
        } else if binding == "venue conflict" {
            let other = ClientOrderId::from("other-spot-client");
            record_venue_order_id(other, venue_order_id, state);
        }

        let original_aliases = state.order_binding(client_order_id, venue_order_id);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        client.query_order(command).unwrap();
        wait_for_spawned_tasks(&client).await;

        if !matches!(binding, "bound" | "amended" | "partially filled") {
            assert_eq!(
                state.order_binding(client_order_id, venue_order_id),
                original_aliases
            );
            assert!(matches!(
                events.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            server.abort();
            return;
        }

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = events.try_recv().unwrap()
        else {
            panic!("expected a typed order report");
        };

        if binding == "bound" {
            assert_dot_spot_order_report(
                &report,
                account_id,
                OrderType::StopLimit,
                OrderStatus::Canceled,
                "0.51989",
                "0.50989",
            );
        } else {
            assert_eq!(report.client_order_id, Some(client_order_id));
            assert_eq!(report.venue_order_id, venue_order_id);
            assert_eq!(report.account_id, account_id);
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.order_side, Some(OrderSide::Buy));
            assert_eq!(report.order_type, OrderType::StopLimit);

            let (status, qty, filled_qty) = if partial {
                (OrderStatus::PartiallyFilled, "0.0100", "0.0080")
            } else {
                (OrderStatus::Triggered, "0.0112", "0.0000")
            };

            assert_eq!(report.order_status, status);
            assert_eq!(report.quantity, Quantity::from(qty));
            assert_eq!(report.filled_qty, Quantity::from(filled_qty));
            assert_eq!(report.price, None);
            assert_eq!(report.trigger_price, None);
        }

        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[rstest]
    #[case::placement_price(0, true, true)]
    #[case::explicit_direction(2, true, false)]
    #[case::external(0, false, false)]
    #[tokio::test]
    async fn test_spot_stop_query_keeps_verified_type_and_filters_stale_terms(
        #[case] direction: i32,
        #[case] verified: bool,
        #[case] filtered: bool,
        #[values(false, true)] fast: bool,
    ) {
        let mut rows = dot_spot_order_response();
        let raw = &mut rows["result"]["list"][0];
        raw["orderStatus"] = "New".into();
        raw["triggerDirection"] = direction.into();
        raw["basePrice"] = "0.52000".into();

        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(fast));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let mut order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let cid = order.client_order_id();
        let instrument_id = order.instrument_id();
        let command = QueryOrder::new(
            order.trader_id(),
            Some(client.core.client_id),
            order.strategy_id(),
            instrument_id,
            cid,
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        if verified {
            let time = UnixNanos::from(1_798_563_231_911_000_000);
            let qty = Quantity::from("0.0112");
            let price = Some(Price::from("0.50872"));
            let trigger = Some(Price::from("0.52002"));
            let amendment = OrderEventAny::Updated(OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                cid,
                qty,
                UUID4::new(),
                time,
                time,
                true,
                Some(venue),
                Some(account),
                price,
                trigger,
                None,
                false,
                None,
            ));
            order.apply(amendment).unwrap();
            cache
                .borrow_mut()
                .add_order(order, None, Some(client.core.client_id), false)
                .unwrap();

            let mut confirmed =
                sample_order_status_report(cid, instrument_id, OrderStatus::Triggered, None);
            confirmed.account_id = account;
            confirmed.venue_order_id = venue;
            confirmed.order_type = OrderType::StopLimit;
            confirmed.order_side = Some(OrderSide::Buy);
            confirmed.quantity = qty;
            confirmed.price = price;
            confirmed.trigger_price = trigger;
            confirmed.ts_last = time;
            reconcile_report(&client, &confirmed);
        }

        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        client.query_order(command).unwrap();
        wait_for_spawned_tasks(&client).await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = events.try_recv().unwrap()
        else {
            panic!("expected a venue-classified order report");
        };
        assert_eq!(report.account_id, account);
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, venue);
        assert_eq!(
            report.order_type,
            if verified && direction == 0 {
                OrderType::StopLimit
            } else {
                OrderType::LimitIfTouched
            },
        );
        assert_eq!(report.order_side, Some(OrderSide::Buy));
        assert_eq!(report.order_status, OrderStatus::Triggered);
        assert_eq!(
            report.quantity,
            Quantity::from(if filtered { "0.0112" } else { "0.0100" })
        );
        assert_eq!(report.filled_qty, Quantity::from("0.0000"));
        assert_eq!(report.price, (!filtered).then(|| Price::from("0.50989")));
        assert_eq!(
            report.trigger_price,
            (!filtered).then(|| Price::from("0.51989"))
        );
        assert!(events.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn test_spot_stop_demo_confirmation_keeps_current_dispatch_binding() {
        let (mut client, cache, server) = dot_spot_order_client(dot_spot_order_response()).await;
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let instrument = order.instrument_id();
        let cid = order.client_order_id();
        let strategy = order.strategy_id();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        let mut active = sample_order_status_report(cid, instrument, OrderStatus::Triggered, None);
        active.venue_order_id = venue;
        active.account_id = account;
        active.order_type = OrderType::StopLimit;
        active.order_side = Some(OrderSide::Buy);
        reconcile_report(&client, &active);
        let state = &client.dispatch_state;
        let intents = SpotOrderIdentities::for_order(
            &client.core,
            &client.dispatch_state,
            Some(BybitProductType::Spot),
            Some(cid),
            Some(venue),
        );

        let resolve = |row: &BybitOrder, account, instrument| {
            intents.resolve_tracked(state, row, account, instrument)
        };

        let (report, status, classified_locally) = client
            .http_client
            .query_order_with_status(
                account,
                BybitProductType::Spot,
                instrument,
                Some(cid),
                Some(venue),
                None,
                Some(&resolve),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(classified_locally);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        let replacement = VenueOrderId::from("spot-dot-moved-before-cancel-confirmed");
        record_venue_order_id(cid, replacement, state);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(sender);
        emit_cancel_confirmation(
            &client.http_client,
            state,
            &client.emitter,
            strategy,
            cid,
            &report,
            status,
            classified_locally,
        );
        assert_eq!(
            state.order_binding(cid, replacement),
            (Some(replacement), Some(cid))
        );
        assert!(events.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn test_spot_stop_cold_fallback_rejects_conflicting_alias() {
        let mut rows = dot_spot_order_response();
        let raw = &mut rows["result"]["list"][0];
        raw["orderStatus"] = "Untriggered".into();
        raw["triggerPrice"] = "0.52001".into();
        let wire = serde_json::from_value(raw.clone()).unwrap();
        let (mut client, cache, server) = dot_spot_order_client(rows).await;
        client.dispatch_state = Arc::new(WsDispatchState::new(true));
        let account = client.core.account_id;
        let venue = VenueOrderId::from(DOT_STOP_VENUE_ID);
        let mut order = dot_spot_conditional(OrderType::StopLimit, account, venue);
        let cid = order.client_order_id();
        let instrument = order.instrument_id();
        let ts = UnixNanos::from(1_798_563_231_911_000_000);

        let amended = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            instrument,
            cid,
            order.quantity(),
            UUID4::new(),
            ts,
            ts,
            false,
            Some(venue),
            Some(account),
            order.price(),
            Some(Price::from("0.52002")),
            None,
            false,
            None,
        );

        order.apply(OrderEventAny::Updated(amended)).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.core.client_id), false)
            .unwrap();
        let mut working = sample_order_status_report(cid, instrument, OrderStatus::Accepted, None);
        working.account_id = account;
        working.venue_order_id = venue;
        working.order_type = OrderType::StopLimit;
        working.order_side = Some(OrderSide::Buy);
        reconcile_report(&client, &working);
        let state = &client.dispatch_state;
        let replacement = VenueOrderId::from("spot-dot-new-binding");
        record_venue_order_id(cid, replacement, state);

        let identities = SpotOrderIdentities::for_order(
            &client.core,
            &client.dispatch_state,
            Some(BybitProductType::Spot),
            Some(cid),
            Some(venue),
        );
        let point = identities.resolve_tracked(state, &wire, account, instrument);
        let report = client
            .generate_order_status_report(&dot_spot_order_query())
            .await;
        let conflict = "Bybit Spot order spot-dot-venue no longer matches its tracked identity";
        assert_eq!(
            state.order_binding(cid, replacement),
            (Some(replacement), Some(cid))
        );
        assert_eq!(report.unwrap_err().to_string(), conflict);
        assert_eq!(point.unwrap_err().to_string(), conflict);
        server.abort();
    }

    fn spot_stop_response(status: &str, venue_id: &str) -> Json<serde_json::Value> {
        let mut response: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let orders = response["result"]["list"].as_array_mut().unwrap();
        orders.truncate(1);
        let row = &mut orders[0];
        row["orderId"] = venue_id.into();
        row["orderLinkId"] = "spot-stop".into();
        row["symbol"] = "BTCUSDT".into();
        row["orderStatus"] = status.into();
        row["stopOrderType"] = "Stop".into();
        row["triggerPrice"] = "51000.1".into();
        row["basePrice"] = "49000.2".into();
        row["lastPriceOnCreated"] = "".into();
        Json(response)
    }

    #[rstest]
    #[case::activated("Cancelled", BybitOrderStatus::Canceled)]
    #[case::before_activation("Rejected", BybitOrderStatus::Rejected)]
    #[tokio::test]
    async fn test_spot_stop_submit_rejection_across_http_and_websocket(
        #[case] status: &'static str,
        #[case] ws_status: BybitOrderStatus,
        #[values(false, true)] list: bool,
        #[values(false, true)] http_first: bool,
    ) {
        use serde_json::json;

        let reason = "EC_PostOnlyWillTakeLiquidity";
        let release = Arc::new(tokio::sync::Notify::new());
        let wait = Arc::clone(&release);

        let router = Router::new()
            .route(
                "/v5/order/create",
                post(|| async {
                    Json(json!({
                        "retCode": 0, "retMsg": "OK",
                        "result": {"orderId": "spot-venue", "orderLinkId": "spot-stop"}
                    }))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let wait = Arc::clone(&wait);

                    async move {
                        if list && !params.contains_key("orderFilter") {
                            return spot_stop_response("Rejected", "stale");
                        }

                        wait.notified().await;
                        let mut response = spot_stop_response(status, "spot-venue");
                        response.0["result"]["list"][0]["rejectReason"] = json!(reason);
                        response
                    }
                }),
            );

        let (mut client, cache, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let instrument_id = cache_spot_instrument(&client);
        let cid = ClientOrderId::from("spot-stop");
        let vid = VenueOrderId::from("spot-venue");
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("51100.1"))
            .trigger_price(Price::from("51000.1"))
            .post_only(true)
            .build();
        let trader = order.trader_id();
        let strategy = order.strategy_id();
        let ts = UnixNanos::default();
        let command_id = UUID4::new();
        let submit =
            SubmitOrder::from_order(&order, trader, Some(*BYBIT_CLIENT_ID), None, command_id, ts);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        if list {
            let orders = OrderList::new(
                OrderListId::from("OL-1"),
                instrument_id,
                strategy,
                vec![cid],
                ts,
            );

            client
                .submit_order_list(SubmitOrderList::new(
                    trader,
                    submit.client_id,
                    strategy,
                    orders,
                    vec![submit.order_init],
                    None,
                    None,
                    None,
                    submit.command_id,
                    ts,
                    None,
                    None,
                ))
                .unwrap();
        } else {
            client.submit_order(submit).unwrap();
        }

        assert_next_submitted(&mut rx, cid);
        let mut message = restored_order_message(ws_status, "51100.1", "1700000005000");

        let BybitWsMessage::AccountOrder(msg) = &mut message else {
            unreachable!()
        };

        let row = &mut msg.data[0];
        row.category = BybitProductType::Spot;
        row.order_id = Ustr::from(vid.as_str());
        row.order_link_id = Ustr::from(cid.as_str());
        row.reject_reason = Ustr::from(reason);
        row.trigger_price = "51000.1".to_string();

        if !http_first {
            dispatch_restored(&client, &message);
        }

        release.notify_one();
        wait_for_spawned_tasks(&client).await;
        server.abort();

        if ws_status == BybitOrderStatus::Canceled {
            let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = rx.try_recv().unwrap()
            else {
                panic!("expected acceptance before trigger");
            };

            assert_eq!(accepted.client_order_id, cid);
            assert_eq!(accepted.venue_order_id, vid);

            let ExecutionEvent::Order(OrderEventAny::Triggered(triggered)) = rx.try_recv().unwrap()
            else {
                panic!("expected trigger before rejection");
            };

            assert_eq!(triggered.client_order_id, cid);
            assert_eq!(triggered.venue_order_id, Some(vid));
        }

        let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = rx.try_recv().unwrap()
        else {
            panic!("expected post-only rejection");
        };

        assert_eq!(rejected.client_order_id, cid);
        assert_eq!(rejected.strategy_id, strategy);
        assert_eq!(rejected.instrument_id, instrument_id);
        assert_eq!(rejected.reason.as_str(), reason);
        assert_eq!(rejected.causation_id, http_first.then_some(command_id));
        assert!(rejected.due_post_only);
        assert!(!client.dispatch_state.order_identities.contains_key(&cid));
        dispatch_restored(&client, &message);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::mixed_page(false, "49000.2")]
    #[case::stop_filter(true, "49000.2")]
    #[case::ambiguous_direction(false, "51000.1")]
    #[tokio::test]
    async fn test_spot_stop_lookup_after_acknowledgment(
        #[case] fallback: bool,
        #[case] base_price: &'static str,
        #[values(false, true)] amend: bool,
    ) {
        use serde_json::json;

        let (writes, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let (reads, mut queries) = tokio::sync::mpsc::unbounded_channel();

        let endpoint = if amend {
            "/v5/order/amend"
        } else {
            "/v5/order/create"
        };

        let router = Router::new()
            .route(
                endpoint,
                post(move || {
                    writes.send(()).unwrap();
                    std::future::ready(Json(json!({
                        "retCode": 0, "retMsg": "OK",
                        "result": {"orderId": "spot-venue", "orderLinkId": "spot-stop"}
                    })))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let filtered = params.contains_key("orderFilter");
                    reads.send(params).unwrap();
                    let mut response = spot_stop_response("Untriggered", "spot-venue");
                    let orders = response.0["result"]["list"].as_array_mut().unwrap();
                    orders[0]["basePrice"] = json!(base_price);
                    let mut stale = orders[0].clone();
                    stale["orderStatus"] = json!("Rejected");
                    let mut wrong_link = stale.clone();
                    wrong_link["orderLinkId"] = json!("other-link");
                    stale["orderId"] = json!("other-venue");

                    if fallback && !filtered {
                        orders.clear();
                    }

                    orders.insert(0, wrong_link);
                    orders.insert(0, stale);
                    std::future::ready(response)
                }),
            );

        let (client, _, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let instrument_id = cache_spot_instrument(&client);
        let cid = ClientOrderId::from("spot-stop");
        let account_id = client.core.account_id;
        let trigger = Some(Price::from("51000.1"));

        let result = if amend {
            client
                .http_client
                .modify_order(
                    account_id,
                    BybitProductType::Spot,
                    instrument_id,
                    Some(cid),
                    None,
                    None,
                    None,
                    trigger,
                )
                .await
        } else {
            client
                .http_client
                .submit_order(
                    account_id,
                    BybitProductType::Spot,
                    instrument_id,
                    cid,
                    OrderSide::Buy,
                    OrderType::StopLimit,
                    Quantity::from("0.010"),
                    None,
                    Some(Price::from("51100.1")),
                    trigger,
                    None,
                    false,
                    false,
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
        };

        assert_eq!(requests.try_recv(), Ok(()));
        assert!(requests.try_recv().is_err());

        if base_price == "51000.1" {
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("Cannot determine Spot trigger direction"));

            if amend {
                assert_eq!(
                    classify_modify_http_failure(&error),
                    CommandFailure::Ambiguous(error.to_string())
                );
            } else {
                assert_eq!(submit_rejection_reason(&error), None);
            }
        } else {
            let report = result.unwrap();
            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.venue_order_id, VenueOrderId::from("spot-venue"));
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert_eq!(report.order_type, OrderType::StopLimit);
            assert_eq!(report.trigger_price, trigger);
        }

        let mut expected = AHashMap::from_iter([
            ("category".to_string(), "spot".to_string()),
            ("symbol".to_string(), "BTCUSDT".to_string()),
            ("orderId".to_string(), "spot-venue".to_string()),
        ]);
        assert_eq!(queries.try_recv().unwrap(), expected);

        if fallback {
            expected.insert("orderFilter".to_string(), "StopOrder".to_string());
            assert_eq!(queries.try_recv().unwrap(), expected);
        }

        assert!(queries.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_limit_amendment_lookup_uses_venue_id() {
        use serde_json::json;

        let (reads, mut queries) = tokio::sync::mpsc::unbounded_channel();

        let router = Router::new()
            .route(
                "/v5/order/amend",
                post(|| async {
                    Json(json!({
                        "retCode": 0, "retMsg": "OK",
                        "result": {"orderId": "limit-venue", "orderLinkId": ""}
                    }))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    reads.send(params).unwrap();
                    let mut response = spot_stop_response("New", "limit-venue");
                    let row = &mut response.0["result"]["list"][0];
                    row["orderLinkId"] = json!("");
                    row["stopOrderType"] = json!("");
                    row["triggerPrice"] = json!("0");
                    row["price"] = json!("49000.1");
                    std::future::ready(response)
                }),
            );

        let (client, _, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let instrument_id = cache_spot_instrument(&client);
        let venue_id = VenueOrderId::from("limit-venue");
        let price = Some(Price::from("49000.1"));
        let report = client
            .http_client
            .modify_order(
                client.core.account_id,
                BybitProductType::Spot,
                instrument_id,
                Some(ClientOrderId::from("local-id")),
                Some(venue_id),
                None,
                price,
                None,
            )
            .await
            .unwrap();

        let query = queries.try_recv().unwrap();
        assert_eq!(query["orderId"], "limit-venue");
        assert!(!query.contains_key("orderFilter"));
        assert!(queries.try_recv().is_err());
        assert_eq!(report.venue_order_id, venue_id);
        assert_eq!(report.client_order_id, None);
        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.price, price);
        assert_eq!(report.trigger_price, None);
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_spot_cancel_polls_past_stale_history() {
        let (writes, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let reads = Arc::new(AtomicUsize::new(0));

        let router = Router::new()
            .route(
                "/v5/order/cancel",
                post(move || {
                    writes.send(()).unwrap();
                    std::future::ready(Json(serde_json::json!({
                        "retCode":0, "retMsg":"OK",
                        "result":{"orderId":"spot-venue","orderLinkId":"spot-stop"}
                    })))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move || {
                    let venue_id = if reads.fetch_add(1, Ordering::Relaxed) < 2 {
                        "stale"
                    } else {
                        "spot-venue"
                    };

                    std::future::ready(spot_stop_response("Deactivated", venue_id))
                }),
            )
            .route(
                "/v5/order/history",
                get(|| async {
                    let mut stale = spot_stop_response("Cancelled", "spot-venue");
                    stale.0["result"]["list"][0]["orderLinkId"] = "different".into();
                    stale
                }),
            );

        let (client, _, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let instrument_id = cache_spot_instrument(&client);
        let cid = ClientOrderId::from("spot-stop");

        let report = client
            .http_client
            .cancel_order(
                client.core.account_id,
                BybitProductType::Spot,
                instrument_id,
                Some(cid),
                None,
            )
            .await
            .unwrap();

        assert_eq!(requests.try_recv(), Ok(()));
        assert!(requests.try_recv().is_err());
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, VenueOrderId::from("spot-venue"));
        assert_eq!(report.order_status, OrderStatus::Canceled);
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_http_spot_stop_cancel_payload(
        #[values(false, true)] batch: bool,
        #[values(false, true)] link_only: bool,
    ) {
        use serde_json::json;

        let (writes, mut requests) = tokio::sync::mpsc::unbounded_channel();

        let (endpoint, lookup) = if batch {
            ("/v5/order/cancel-batch", "/v5/order/history")
        } else {
            ("/v5/order/cancel", "/v5/order/realtime")
        };

        let first = Arc::new(AtomicBool::new(!batch));

        let router = Router::new()
            .route(
                endpoint,
                post(move |Json(body): Json<serde_json::Value>| {
                    writes.send(body).unwrap();
                    let ids = json!({"orderId":"spot-venue","orderLinkId":"spot-stop"});

                    let result = if batch { json!({"list":[ids]}) } else { ids };
                    std::future::ready(Json(json!({"retCode":0,"retMsg":"OK","result":result})))
                }),
            )
            .route(
                lookup,
                get(move || {
                    let mut response = spot_stop_response("Deactivated", "spot-venue");
                    let orders = response.0["result"]["list"].as_array_mut().unwrap();
                    let mut stale = orders[0].clone();
                    stale["orderId"] = json!("unrelated");

                    if first.swap(false, Ordering::Relaxed) {
                        orders.clear();
                    }

                    if link_only {
                        let mut wrong_link =
                            orders.first().cloned().unwrap_or_else(|| stale.clone());
                        wrong_link["orderLinkId"] = json!("unrelated-link");
                        orders.insert(0, wrong_link);
                    }

                    orders.insert(0, stale);
                    std::future::ready(response)
                }),
            );

        let (client, _, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let instrument_id = cache_spot_instrument(&client);
        let account_id = client.core.account_id;
        let cid = Some(ClientOrderId::from("spot-stop"));
        let venue_order_id = VenueOrderId::from("spot-venue");
        let vid = (!link_only).then_some(venue_order_id);

        let report = if batch {
            let reports = client
                .http_client
                .batch_cancel_orders(
                    account_id,
                    BybitProductType::Spot,
                    vec![instrument_id],
                    vec![cid],
                    vec![vid],
                )
                .await
                .unwrap();
            assert_eq!(reports.len(), 1);
            reports.into_iter().next().unwrap()
        } else {
            client
                .http_client
                .cancel_order(account_id, BybitProductType::Spot, instrument_id, cid, vid)
                .await
                .unwrap()
        };

        let mut entry = json!({"symbol":"BTCUSDT"});
        if link_only {
            entry["orderLinkId"] = json!("spot-stop");
        } else {
            entry["orderId"] = json!("spot-venue");
        }

        let expected = if batch {
            json!({"category":"spot", "request":[entry]})
        } else {
            entry["category"] = json!("spot");
            entry
        };

        assert_eq!(requests.try_recv().unwrap(), expected);
        assert!(requests.try_recv().is_err());
        assert_eq!(report.client_order_id, cid);
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.trigger_price, Some(Price::from("51000.1")));
        server.abort();
    }

    #[rstest]
    #[case::delayed_success(true, false)]
    #[case::stop_timeout(false, false)]
    #[case::history_timeout(true, true)]
    #[case::both_timeout(false, true)]
    #[tokio::test(start_paused = true)]
    async fn test_spot_cancel_all_shares_deadline(
        #[case] stop_accepted: bool,
        #[case] history_timeout: bool,
    ) {
        let (requests, mut bodies) = tokio::sync::mpsc::unbounded_channel();
        let (history, mut reads) = tokio::sync::mpsc::unbounded_channel();

        let router = Router::new()
            .route(
                "/v5/order/cancel-all",
                post(move |Json(body): Json<serde_json::Value>| {
                    let requests = requests.clone();

                    async move {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        requests.send((body, tx)).unwrap();

                        if rx.await.is_err() {
                            std::future::pending::<()>().await;
                        }

                        cancel_all_acceptance().await
                    }
                }),
            )
            .route(
                "/v5/order/history",
                get(move || {
                    let history = history.clone();

                    async move {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        history.send(tx).unwrap();

                        if rx.await.is_err() {
                            std::future::pending::<()>().await;
                        }

                        cancel_all_acceptance().await
                    }
                }),
            );

        let (client, _, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let instrument_id = cache_spot_instrument(&client);
        let account_id = client.core.account_id;
        let http = client.http_client.clone();

        let result = with_clock_hold("Spot cancel-all requests", async {
            let request = tokio::spawn(async move {
                http.cancel_all_orders(account_id, BybitProductType::Spot, instrument_id)
                    .await
            });

            let (body, release_stop) = bodies.recv().await.unwrap();
            assert_eq!(
                body,
                serde_json::json!({"symbol":"BTCUSDT","category":"spot","orderFilter":"StopOrder"})
            );

            if stop_accepted {
                tokio::time::advance(Duration::from_secs(2)).await;
                release_stop.send(()).unwrap();
            } else {
                tokio::time::advance(Duration::from_millis(7499)).await;
                tokio::task::yield_now().await;
                assert!(bodies.try_recv().is_err());
                tokio::time::advance(Duration::from_millis(1)).await;
            }

            let (body, release_active) = bodies.recv().await.unwrap();
            assert_eq!(
                body,
                serde_json::json!({"symbol":"BTCUSDT","category":"spot"})
            );
            tokio::time::advance(Duration::from_secs(if stop_accepted { 11 } else { 6 })).await;
            release_active.send(()).unwrap();
            let release_history = reads.recv().await.unwrap();

            let remaining = if stop_accepted { 2000 } else { 1500 };
            tokio::time::advance(Duration::from_millis(remaining - 1)).await;
            tokio::task::yield_now().await;
            assert!(!request.is_finished());

            if history_timeout {
                tokio::time::advance(Duration::from_millis(1)).await;
            } else {
                release_history.send(()).unwrap();
            }

            request.await.unwrap()
        })
        .await;

        if history_timeout {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("timed out confirming Bybit cancel-all")
            );
        } else if stop_accepted {
            assert!(result.unwrap().is_empty());
        } else {
            assert!(result.unwrap_err().to_string().contains("StopOrder"));
        }

        assert!(bodies.try_recv().is_err());
        assert!(reads.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case::waiting("Deactivated", true)]
    #[case::triggered("Cancelled", false)]
    #[tokio::test]
    async fn test_spot_cancel_all_confirms_matching_order_after_ambiguous_reply(
        #[case] status: &'static str,
        #[case] fail_stop: bool,
    ) {
        let (writes, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let (queries, mut reads) = tokio::sync::mpsc::unbounded_channel();
        let queries_seen = Arc::new(AtomicUsize::new(0));

        let router = Router::new()
            .route("/v5/order/cancel-all", post(move |Json(body): Json<serde_json::Value>| {
                let fail = body.get("orderFilter").is_some() == fail_stop;
                writes.send(body).unwrap();

                async move {
                    if fail {
                        Json(serde_json::json!({"retCode":10016,"retMsg":"Server error","result":{}}))
                    } else {
                        cancel_all_acceptance().await
                    }
                }
            }))
            .route("/v5/order/history", get(move || async move { spot_stop_response(status, "unrelated") }))
            .route("/v5/order/realtime", get(move |Query(query): Query<AHashMap<String, String>>| {
                queries.send(query).unwrap();

                let venue_id = if queries_seen.fetch_add(1, Ordering::Relaxed) < 2 { "unrelated" } else { "spot-venue" };
                std::future::ready(spot_stop_response(status, venue_id))
            }));

        let (mut client, cache, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Demo).await;
        let instrument_id = cache_spot_instrument(&client);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let cid = ClientOrderId::from("spot-stop");
        let vid = VenueOrderId::from("spot-venue");
        let owner = StrategyId::from("OWNER-002");
        let mut order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(instrument_id)
            .strategy_id(owner)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.010"))
            .price(Price::from("49010.0"))
            .trigger_price(Price::from("51000.1"))
            .build();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                client.core.account_id,
                vid,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
        let mut report =
            sample_order_status_report(cid, instrument_id, OrderStatus::Accepted, None);
        report.order_type = OrderType::StopLimit;
        report.venue_order_id = vid;
        reconcile_report(&client, &report);
        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("REQUEST-001"),
                instrument_id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_eq!(requests.try_recv().unwrap()["orderFilter"], "StopOrder");
        assert!(requests.try_recv().unwrap().get("orderFilter").is_none());
        assert!(requests.try_recv().is_err());

        for _ in 0..3 {
            assert_eq!(reads.try_recv().unwrap()["orderId"], "spot-venue");
        }

        assert!(reads.try_recv().is_err());

        if status == "Cancelled" {
            let ExecutionEvent::Order(OrderEventAny::Triggered(triggered)) =
                events.try_recv().unwrap()
            else {
                panic!("expected trigger for an active stop");
            };

            assert_eq!(triggered.client_order_id, cid);
            assert_eq!(triggered.venue_order_id, Some(vid));
            assert_eq!(triggered.strategy_id, owner);
        }

        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = events.try_recv().unwrap()
        else {
            panic!("expected matching cancellation");
        };

        assert_eq!(canceled.client_order_id, cid);
        assert_eq!(canceled.venue_order_id, Some(vid));
        assert_eq!(canceled.strategy_id, owner);
        assert!(events.try_recv().is_err());
        assert!(client.dispatch_state.order_was_terminal(cid));
        server.abort();
    }

    #[rstest]
    #[case::reports(false)]
    #[case::ordinary_history_error(true)]
    #[tokio::test]
    async fn test_demo_http_cancel_all_snapshot(#[case] history_fails: bool) {
        let empty: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_history_empty.json")).unwrap();
        let realtime = empty.clone();
        let mut history: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        history["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        history["result"]["list"][0]["orderStatus"] = serde_json::json!("PartiallyFilledCanceled");
        history["result"]["list"][0]["cumExecQty"] = serde_json::json!("0.003");
        history["result"]["list"][0]["avgPrice"] = serde_json::json!("3930.41");

        let history = if history_fails {
            serde_json::json!({"retCode": 10001, "retMsg": "ordinary history unavailable", "result": {}})
        } else {
            history
        };

        let queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);

        let history = get(move |Query(mut params): Query<AHashMap<String, String>>| {
            let history = history.clone();
            let recorded = Arc::clone(&recorded);
            async move {
                recorded.lock().await.push(params.remove("orderStatus"));
                Json(history)
            }
        });

        let router = Router::new().route(
            "/v5/order/cancel-all",
            post(move || std::future::ready(Json(empty.clone()))),
        );
        let (client, _, server) =
            order_report_client_with_history(realtime, router, history, BybitEnvironment::Demo)
                .await;
        let account_id = client.core.account_id;
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let result = client
            .http_client
            .cancel_all_orders(account_id, BybitProductType::Linear, instrument_id)
            .await;

        assert_eq!(*queries.lock().await, vec![None]);

        if history_fails {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Bybit error 10001: ordinary history unavailable",
            );
        } else {
            let reports = result.unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].account_id, account_id);
            assert_eq!(reports[0].instrument_id, instrument_id);
            assert_eq!(
                reports[0].client_order_id,
                Some(ClientOrderId::from("client-open-1"))
            );
            assert_eq!(
                reports[0].venue_order_id,
                VenueOrderId::from("open-order-1")
            );
            assert_eq!(reports[0].order_status, OrderStatus::Canceled);
            assert_eq!(reports[0].filled_qty, Quantity::from("0.003"));
        }

        server.abort();
    }

    #[rstest]
    #[case::working("New", "0", false)]
    #[case::filled("Filled", "0.010", false)]
    #[case::terminal_history_unavailable("New", "0", true)]
    #[tokio::test]
    async fn test_cancel_all_orders_leaves_unconfirmed_cancellation_open(
        #[case] status: &str,
        #[case] filled_qty: &str,
        #[case] terminal_history_fails: bool,
    ) {
        let json = crate::common::testing::load_test_json("http_get_orders_realtime.json");
        let mut orders: serde_json::Value = serde_json::from_str(&json).unwrap();
        orders["result"]["list"][0]["orderStatus"] = serde_json::json!(status);
        orders["result"]["list"][0]["cumExecQty"] = serde_json::json!(filled_qty);
        orders["result"]["list"][0]["avgPrice"] = serde_json::json!("3930.41");
        let mut empty = orders.clone();
        empty["result"]["list"] = serde_json::json!([]);
        let history = empty.clone();
        let queried = Arc::new(AtomicBool::new(false));
        let query_observed = Arc::clone(&queried);
        let terminal_queried = Arc::new(AtomicBool::new(false));
        let terminal_query_observed = Arc::clone(&terminal_queried);

        let router = Router::new()
            .route(
                "/v5/order/cancel-all",
                post(move || std::future::ready(Json(empty.clone()))),
            )
            .route(
                "/v5/order/history",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let terminal = params.contains_key("orderStatus");
                    if terminal {
                        assert_eq!(
                            params.get("orderStatus").map(String::as_str),
                            Some("Cancelled,Rejected,Deactivated")
                        );
                        terminal_query_observed.store(true, Ordering::Relaxed);
                    }

                    let response = if terminal_history_fails && terminal {
                        serde_json::json!({
                            "retCode": 10001, "retMsg": "terminal history unavailable", "result": {}
                        })
                    } else {
                        history.clone()
                    };

                    std::future::ready(Json(response))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move || {
                    query_observed.store(true, Ordering::Relaxed);
                    std::future::ready(Json(orders.clone()))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (mut client, cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        // An unconfirmed cancellation polls until this deadline, so the test spends it in full
        client.config.http_timeout_secs = 3;
        client.config.retry_delay_initial_ms = 10;
        client.http_client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(format!("http://{addr}")),
            15,
            0,
            10,
            10,
            5_000,
            None,
        )
        .unwrap();
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = instrument_id;
        client.http_client.cache_instrument(instrument.into());
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("client-open-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.01"))
            .price(Price::from("3930.41"))
            .build();
        let accepted = TestOrderEventStubs::accepted(
            &order,
            client.core.account_id,
            VenueOrderId::from("open-order-1"),
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();
        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                order.strategy_id(),
                instrument_id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { client.pending_tasks.all_finished() },
            Duration::from_secs(15),
        )
        .await;

        assert!(queried.load(Ordering::Relaxed));
        assert!(terminal_queried.load(Ordering::Relaxed));
        assert_eq!(
            cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Accepted
        );
        assert!(rx.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn test_cancel_all_emits_history_confirmation_before_next_read_finishes() {
        let mut response: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        response["result"]["list"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        response["result"]["list"][0]["orderStatus"] = serde_json::json!("Cancelled");
        let orders = response["result"]["list"].as_array().unwrap().clone();
        let ordinary_started = Arc::new(tokio::sync::Notify::new());
        let ordinary_observed = Arc::clone(&ordinary_started);
        let release_ordinary = Arc::new(tokio::sync::Notify::new());
        let ordinary_gate = Arc::clone(&release_ordinary);

        let router = Router::new()
            .route("/v5/order/cancel-all", post(cancel_all_acceptance))
            .route(
                "/v5/order/history",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let mut response = response.clone();
                    let ordinary_observed = Arc::clone(&ordinary_observed);
                    let ordinary_gate = Arc::clone(&ordinary_gate);

                    async move {
                        if !params.contains_key("orderStatus") {
                            ordinary_observed.notify_one();
                            ordinary_gate.notified().await;
                            response["result"]["list"] = serde_json::json!([]);
                        }

                        Json(response)
                    }
                }),
            );

        let (client, mut events, server) = cancel_all_confirmation_events(router, &orders).await;

        tokio::time::timeout(Duration::from_secs(15), ordinary_started.notified())
            .await
            .unwrap();
        let event = events
            .try_recv()
            .expect("expected cancellation before the next history response");
        release_ordinary.notify_one();
        wait_for_spawned_tasks(&client).await;

        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event else {
            panic!("expected OrderCanceled, was {event:?}");
        };

        assert_eq!(
            canceled.client_order_id,
            ClientOrderId::from("client-open-1")
        );
        assert_eq!(
            canceled.venue_order_id,
            Some(VenueOrderId::from("open-order-1"))
        );
        assert_eq!(canceled.strategy_id, StrategyId::from("S-001"));
        assert_eq!(canceled.causation_id, None);
        assert!(events.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn test_cancel_all_checks_other_orders_after_lookup_failure() {
        let response: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let orders = response["result"]["list"].as_array().unwrap().clone();
        let mut empty = response.clone();
        empty["result"]["list"] = serde_json::json!([]);
        let history = empty.clone();
        let attempted = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let attempted_record = Arc::clone(&attempted);

        let router = Router::new()
            .route("/v5/order/cancel-all", post(cancel_all_acceptance))
            .route(
                "/v5/order/history",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let page = if params.contains_key("orderStatus") {
                        serde_json::json!({"retCode": 10001, "retMsg": "terminal history unavailable", "result": {}})
                    } else {
                        history.clone()
                    };

                    std::future::ready(Json(page))
                }),
            )
            .route(
                "/v5/order/realtime",
                get(move |Query(params): Query<AHashMap<String, String>>| {
                    let response = response.clone();
                    let mut page = empty.clone();
                    let attempted = Arc::clone(&attempted_record);

                    async move {
                        let id = &params["orderId"];
                        let mut attempted = attempted.lock().await;
                        if attempted.first().is_some_and(|first| first != id) {
                            let mut order = response["result"]["list"]
                                .as_array().unwrap().iter().find(|row| row["orderId"] == id.as_str())
                                .unwrap().clone();
                            order["orderStatus"] = serde_json::json!("Cancelled");
                            page["result"]["list"] = serde_json::json!([order]);
                        }

                        attempted.push(id.clone());
                        Json(page)
                    }
                }),
            );

        let (client, mut events, server) = cancel_all_confirmation_events(router, &orders).await;
        wait_for_spawned_tasks(&client).await;

        let attempted = attempted.lock().await;
        let first = &attempted[0];
        let second = orders
            .iter()
            .position(|row| row["orderId"] != first.as_str())
            .unwrap();
        let expected = &orders[second];
        let expected_venue_id = expected["orderId"].as_str().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = events.try_recv().unwrap()
        else {
            panic!("expected an OrderCanceled event");
        };

        assert_eq!(
            *attempted,
            [first.as_str(), first.as_str(), expected_venue_id]
        );
        assert_eq!(
            canceled.client_order_id,
            ClientOrderId::from(expected["orderLinkId"].as_str().unwrap())
        );
        assert_eq!(
            canceled.venue_order_id,
            Some(VenueOrderId::from(expected_venue_id))
        );
        assert_eq!(
            canceled.strategy_id,
            StrategyId::from(format!("S-00{}", second + 1))
        );
        assert!(events.try_recv().is_err());
        server.abort();
    }

    async fn cancel_all_confirmation_events(
        router: Router,
        orders: &[serde_json::Value],
    ) -> (
        BybitExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (mut client, cache, server) =
            execution_client_with_order_routes(router, BybitEnvironment::Mainnet).await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");

        for (index, row) in orders.iter().enumerate() {
            let order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from(row["orderLinkId"].as_str().unwrap()))
                .strategy_id(StrategyId::from(format!("S-00{}", index + 1)))
                .side([OrderSide::Buy, OrderSide::Sell][index])
                .quantity(Quantity::from("0.01"))
                .price(Price::from(row["price"].as_str().unwrap()))
                .build();
            let venue_order_id = VenueOrderId::from(row["orderId"].as_str().unwrap());
            let accepted =
                TestOrderEventStubs::accepted(&order, client.core.account_id, venue_order_id);
            cache
                .borrow_mut()
                .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
                .unwrap();
            cache.borrow_mut().update_order(&accepted).unwrap();
        }

        let command = CancelAllOrders::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.cancel_all_orders(command).unwrap();
        (client, rx, server)
    }

    async fn cancel_all_acceptance() -> Json<serde_json::Value> {
        Json(serde_json::json!({"retCode": 0, "retMsg": "OK", "result": {"list": []}}))
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_cancel_orders_failure_preserves_owning_strategies() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();

        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

        let cancels = ["S-001", "S-002"]
            .into_iter()
            .enumerate()
            .map(|(index, owner)| {
                CancelOrder::new(
                    TraderId::from("TESTER-001"),
                    Some(*BYBIT_CLIENT_ID),
                    StrategyId::from(owner),
                    instrument_id,
                    ClientOrderId::from(format!("O-BATCH-OWNER-{index}")),
                    Some(VenueOrderId::from(format!("BYBIT-BATCH-{index}"))),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect::<Vec<_>>();

        client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                cancels.clone(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        let mut actual = Vec::new();

        for _ in &cancels {
            let event = rx.try_recv().expect("expected OrderCancelDenied event");
            match event {
                ExecutionEvent::Order(OrderEventAny::CancelDenied(rejected)) => {
                    actual.push((
                        rejected.client_order_id,
                        rejected.strategy_id,
                        rejected.causation_id,
                    ));
                }
                event => panic!("expected OrderCancelDenied, was {event:?}"),
            }
        }

        let mut expected: Vec<_> = cancels
            .iter()
            .map(|cancel| {
                (
                    cancel.client_order_id,
                    cancel.strategy_id,
                    Some(cancel.command_id),
                )
            })
            .collect();

        actual.sort_by_key(|entry| entry.0);
        expected.sort_by_key(|entry| entry.0);

        assert_eq!(actual, expected);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_modify_orders_failure_preserves_owning_strategies() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();

        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

        let modifies = ["S-001", "S-002"]
            .into_iter()
            .enumerate()
            .map(|(index, owner)| {
                ModifyOrder::new(
                    TraderId::from("TESTER-001"),
                    Some(*BYBIT_CLIENT_ID),
                    StrategyId::from(owner),
                    instrument_id,
                    ClientOrderId::from(format!("O-BATCH-MODIFY-{index}")),
                    Some(VenueOrderId::from(format!("BYBIT-BATCH-MODIFY-{index}"))),
                    Some(Quantity::from("1")),
                    Some(Price::from("10001.00")),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect::<Vec<_>>();

        client
            .batch_modify_orders(BatchModifyOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                modifies.clone(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        let mut actual = Vec::new();

        for _ in &modifies {
            let event = rx.try_recv().expect("expected OrderModifyDenied event");
            match event {
                ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) => {
                    actual.push((
                        denied.client_order_id,
                        denied.strategy_id,
                        denied.venue_order_id,
                        denied.causation_id,
                    ));
                }
                event => panic!("expected OrderModifyDenied, was {event:?}"),
            }
        }

        let mut expected: Vec<_> = modifies
            .iter()
            .map(|modify| {
                (
                    modify.client_order_id,
                    modify.strategy_id,
                    modify.venue_order_id,
                    Some(modify.command_id),
                )
            })
            .collect();

        actual.sort_by_key(|entry| entry.0);
        expected.sort_by_key(|entry| entry.0);

        assert_eq!(actual, expected);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_modify_orders_denies_invalid_order_iv_and_unsent_valid_sibling() {
        let (mut client, _cache) = test_execution_client();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        client.ws_trade.close().await.unwrap();

        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let invalid_params =
            Params::new([("order_iv".to_string(), serde_json::json!({ "bad": true }))].into());

        let invalid = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-INVALID"),
            instrument_id,
            ClientOrderId::from("O-BATCH-IV-INVALID"),
            Some(VenueOrderId::from("BYBIT-IV-INVALID")),
            Some(Quantity::from("1")),
            Some(Price::from("10001.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(invalid_params),
            None,
            None,
        );

        let valid = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-VALID"),
            instrument_id,
            ClientOrderId::from("O-BATCH-IV-VALID"),
            Some(VenueOrderId::from("BYBIT-IV-VALID")),
            Some(Quantity::from("2")),
            Some(Price::from("10002.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client
            .batch_modify_orders(BatchModifyOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-BATCH"),
                instrument_id,
                vec![invalid.clone(), valid.clone()],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        for modify in [&invalid, &valid] {
            let event = rx.try_recv().expect("expected OrderModifyDenied event");

            let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
                panic!("expected OrderModifyDenied, was {event:?}");
            };

            assert_eq!(denied.client_order_id, modify.client_order_id);
            assert_eq!(denied.strategy_id, modify.strategy_id);
            assert_eq!(denied.venue_order_id, modify.venue_order_id);
            assert_eq!(denied.causation_id, Some(modify.command_id));
        }

        assert!(rx.try_recv().is_err());
    }
}
