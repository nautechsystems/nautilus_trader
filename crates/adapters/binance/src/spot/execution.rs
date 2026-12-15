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

//! Live execution client implementation for the Binance Spot adapter.

use std::{future::Future, sync::Arc, time::Duration};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_common::{
    cache::fifo::FifoCache,
    clients::{ExecutionClient, ExecutionReportTask},
    enums::LogLevel,
    live::runner::get_exec_event_sender,
    messages::execution::{
        BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
        GenerateFillReportsBuilder, GenerateOrderStatusReport, GenerateOrderStatusReports,
        GenerateOrderStatusReportsBuilder, GeneratePositionStatusReports,
        GeneratePositionStatusReportsBuilder, ModifyOrder, QueryAccount, QueryOrder, SubmitOrder,
        SubmitOrderList,
    },
    msgbus::{InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    datetime::NANOSECONDS_IN_MILLISECOND,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControlFactory,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard, TaskRef, TaskSpawner},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{ContingencyType, LiquiditySide, OmsType, OrderStatus, OrderType},
    events::{
        AccountState, OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled,
        OrderDeniedReason, OrderEventAny, OrderExpired, OrderFilled, OrderModifyDenied,
        OrderModifyRejected, OrderRejected, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use ustr::Ustr;

use super::websocket::trading::{
    client::BinanceSpotWsTradingClient,
    messages::BinanceSpotWsTradingMessage,
    parse::{
        parse_spot_account_position, parse_spot_exec_report_to_fill,
        parse_spot_exec_report_to_order_status,
    },
    user_data::{BinanceSpotExecutionReport, BinanceSpotExecutionType, BinanceSpotListStatus},
};
use crate::{
    common::{
        consts::{
            BINANCE_GTX_ORDER_REJECT_CODE, BINANCE_NAUTILUS_SPOT_BROKER_ID,
            BINANCE_NEW_ORDER_REJECTED_CODE, BINANCE_SPOT_POST_ONLY_REJECT_MSG,
            BINANCE_SPOT_SBE_WS_API_DEMO_URL, BINANCE_SPOT_SBE_WS_API_TESTNET_URL,
            BINANCE_SPOT_SBE_WS_API_URL, BINANCE_VENUE, BINANCE_WS_HEARTBEAT_SECS,
        },
        credential::resolve_credentials,
        dispatch::{
            DEDUP_CAPACITY, OrderIdentity, OrderListIdentity, PendingOperation, PendingRequest,
            WsDispatchState, ensure_accepted_emitted,
        },
        encoder::{decode_client_order_id, encode_broker_id},
        enums::{BinanceEnvironment, BinanceOrderStatus, BinanceSide, BinanceTimeInForce},
        error::{
            BINANCE_ORDER_RATE_LIMIT_CODE, BINANCE_RATE_LIMIT_STATUS, is_retryable_http_status,
        },
        execution::order_to_modify,
        failure::{classify_spot_http_failure, classify_venue_failure, sanitize_reason},
        instruments::BinanceInstrumentSelector,
        parse::{
            parse_micros, parse_micros_or_init, parse_millis_or_init, parse_required_decimal,
            parse_required_price_at_precision, parse_required_quantity_at_precision,
        },
        urls::{get_http_base_url_with_us, get_spot_user_stream_url},
    },
    config::BinanceExecutionClientConfig,
    spot::{
        enums::{
            BinanceCancelReplaceMode, BinanceOrderResponseType, BinanceSpotOrderType,
            order_type_to_binance_spot, time_in_force_to_binance_spot,
        },
        http::{
            client::BinanceSpotHttpClient,
            error::BinanceSpotHttpError,
            models::{
                BinanceCancelOpenOrdersResponse, BinanceCancelOrderListResponse,
                BinanceCancelOrderResponse,
            },
            query::{
                CancelOrderParams, CancelReplaceOrderParams, NewOcoOrderListParams, NewOrderParams,
            },
        },
        sbe::spot::{
            list_order_status::ListOrderStatus as SbeListOrderStatus,
            list_status_type::ListStatusType as SbeListStatusType,
            order_status::OrderStatus as SbeOrderStatus,
        },
    },
};

const ACCOUNT_TRADES_MAX_INTERVAL_MS: i64 = 24 * 60 * 60 * 1_000;

const ACCOUNT_TRADES_PAGE_LIMIT: u32 = 1_000;

const WS_RECONNECT_SETUP_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Live execution client for Binance Spot trading.
///
/// Implements the [`ExecutionClient`] trait for order management on Binance Spot
/// and Spot Margin markets. Uses WebSocket or HTTP for order commands. The WebSocket
/// User Data Stream is required for successful execution lifecycle events.
#[derive(Debug)]
pub struct BinanceSpotExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: Arc<BinanceExecutionClientConfig>,
    emitter: ExecutionEventEmitter,
    dispatch_state: Arc<WsDispatchState>,
    lifecycle_lock: Arc<Mutex<()>>,
    http_client: BinanceSpotHttpClient,
    socket_factory: SocketControlFactory,
    ws_trading_client: Option<BinanceSpotWsTradingClient>,
    ws_trading_dispatch: Option<TaskRef>,
    ws_user_data_client: Arc<Mutex<Option<BinanceSpotWsTradingClient>>>,
    ws_user_data_dispatch: Option<TaskRef>,
    instrument_subscription: Option<InstrumentSubscription>,
    listen_key: Option<SecretString>,
    us_credentials: Option<(SecretString, SecretString)>,
    ws_authenticated: Arc<tokio::sync::Notify>,
    ws_user_data_subscribed: Arc<tokio::sync::Notify>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
}

impl BinanceSpotExecutionClient {
    /// Creates a new [`BinanceSpotExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client fails to initialize or credentials are missing.
    pub fn new(
        core: ExecutionClientCore,
        config: BinanceExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        let (api_key, api_secret) = resolve_credentials(
            config
                .api_key
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            config
                .api_secret
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            config.environment,
            config.product_type,
        )?;

        let clock = get_atomic_clock_realtime();
        let socket_factory = SocketControlFactory::new(core.client_id, Some(*BINANCE_VENUE));
        let base_url_http = config.base_url_http.clone().or_else(|| {
            config.us.then(|| {
                get_http_base_url_with_us(config.product_type, config.environment, true).to_string()
            })
        });
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http_client = BinanceSpotHttpClient::new_with_json_responses(
            config.environment,
            clock,
            Some(api_key.clone()),
            Some(api_secret.clone()),
            base_url_http,
            Some(config.recv_window_ms),
            None, // timeout_secs
            proxy_url.clone(),
            config.us,
        )
        .context("failed to construct Binance Spot HTTP client")?
        .with_retry_config(config.retry_config());
        let emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            core.account_type,
            core.base_currency,
        );

        let ws_trading_client = if config.us {
            None
        } else {
            let url = Some(Self::resolve_ws_trading_url(
                config.base_url_ws_trading.clone(),
                config.environment,
            ));
            Some(
                BinanceSpotWsTradingClient::new(
                    url,
                    api_key.clone(),
                    api_secret.clone(),
                    Some(BINANCE_WS_HEARTBEAT_SECS),
                    config.transport_backend,
                )
                .with_proxy(proxy_url)
                .with_recv_window(Some(config.recv_window_ms))
                .with_socket_control(socket_factory.control("binance-spot-trading")),
            )
        };
        let us_credentials = config
            .us
            .then_some((SecretString::from(api_key), SecretString::from(api_secret)));

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            config: Arc::new(config),
            emitter,
            dispatch_state: Arc::new(WsDispatchState::default()),
            lifecycle_lock: Arc::new(Mutex::new(())),
            http_client,
            socket_factory,
            ws_trading_client,
            ws_trading_dispatch: None,
            ws_user_data_client: Arc::new(Mutex::new(None)),
            ws_user_data_dispatch: None,
            instrument_subscription: None,
            listen_key: None,
            us_credentials,
            ws_authenticated: Arc::new(tokio::sync::Notify::new()),
            ws_user_data_subscribed: Arc::new(tokio::sync::Notify::new()),
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
        })
    }

    fn restore_active_orders(&self) {
        for order in crate::common::execution::active_orders(&self.core) {
            let Some(instrument) = self
                .http_client
                .get_instrument(&order.instrument_id().symbol.inner())
            else {
                continue;
            };

            if instrument.id() != order.instrument_id() {
                continue;
            }

            self.dispatch_state
                .restore_order(&order, None, instrument.price_precision());
        }
    }

    fn resolve_ws_trading_url(base_url: Option<String>, environment: BinanceEnvironment) -> String {
        base_url.unwrap_or_else(|| {
            match environment {
                BinanceEnvironment::Live => BINANCE_SPOT_SBE_WS_API_URL,
                BinanceEnvironment::Testnet => BINANCE_SPOT_SBE_WS_API_TESTNET_URL,
                BinanceEnvironment::Demo => BINANCE_SPOT_SBE_WS_API_DEMO_URL,
            }
            .to_string()
        })
    }

    async fn refresh_account_state(&self) -> anyhow::Result<AccountState> {
        self.http_client
            .request_account_state(self.core.account_id)
            .await
    }

    fn update_account_state(&self) {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("query_account", async move {
            let account_state = http_client.request_account_state(account_id).await?;
            let ts_now = clock.get_time_ns();
            emitter.emit_account_state(
                account_state.balances.clone(),
                account_state.margins.clone(),
                account_state.is_reported,
                ts_now,
                account_state.info,
            );
            Ok(())
        });
    }

    fn ws_user_data_active(&self) -> bool {
        let dispatch_running = if self.config.us {
            self.ws_user_data_dispatch
                .as_ref()
                .is_some_and(TaskRef::is_active)
        } else {
            self.ws_trading_dispatch
                .as_ref()
                .is_some_and(TaskRef::is_active)
        };
        let user_data_active = if self.config.us {
            self.ws_user_data_client
                .lock()
                .as_ref()
                .is_some_and(BinanceSpotWsTradingClient::is_user_data_active)
        } else {
            self.ws_trading_client
                .as_ref()
                .is_some_and(BinanceSpotWsTradingClient::is_user_data_active)
        };

        user_data_active && dispatch_running
    }

    fn ensure_ws_user_data_active(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.ws_user_data_active(),
            "Binance Spot user data stream is not active",
        );
        Ok(())
    }

    fn ws_order_transport_active(&self) -> bool {
        self.config.use_ws_trading && self.ws_trading_client.is_some() && self.ws_user_data_active()
    }

    fn submit_order_internal(
        &self,
        cmd: &SubmitOrder,
        params: Option<NewOrderParams>,
    ) -> anyhow::Result<()> {
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;

        let event_emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let instrument_id = order.instrument_id();
        let order_side = order.order_side();
        let order_type = order.order_type();
        let quantity = order.quantity();
        let time_in_force = order.time_in_force();
        let price = order.price();
        let trigger_price = order.trigger_price();
        let is_post_only = order.is_post_only();
        let is_quote_quantity = order.is_quote_quantity();
        let display_qty = order.display_qty();
        let use_gtd = self.config.use_gtd;
        let clock = self.clock;
        let ts_init = self.clock.get_time_ns();

        // Register identity for tracked/external dispatch routing
        self.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id,
                order_side,
                order_type,
                price,
                quantity,
                is_quote_quantity,
                venue_position_id: None,
            },
        );

        if let Some(params) = params {
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let dispatch_state = self.dispatch_state.clone();

            // Pre-register before sending to avoid response racing the insert
            let request_id = ws_client.next_request_id();
            dispatch_state.pending_requests.insert(
                request_id.clone(),
                PendingRequest {
                    command_id: None,
                    client_order_id,
                    venue_order_id: None,
                    operation: PendingOperation::Place,
                },
            );

            self.spawn_task("submit_order_ws", async move {
                if let Err(e) = ws_client
                    .place_order_with_id(request_id.clone(), params)
                    .await
                {
                    dispatch_state.pending_requests.remove(&request_id);
                    log::warn!(
                        "WS submit request failed for {client_order_id}, awaiting reconciliation: {e}"
                    );
                    anyhow::bail!("WS submit order failed: {e}");
                }
                Ok(())
            });
        } else {
            let http_client = self.http_client.clone();
            let dispatch_state = self.dispatch_state.clone();
            log::debug!("WS trading not active, falling back to HTTP for submit_order");

            self.spawn_task("submit_order_http", async move {
                let result = http_client
                    .submit_order(
                        account_id,
                        instrument_id,
                        client_order_id,
                        order_side,
                        order_type,
                        quantity,
                        time_in_force,
                        price,
                        trigger_price,
                        is_post_only,
                        is_quote_quantity,
                        display_qty,
                        use_gtd,
                    )
                    .await;

                match result {
                    Ok(report) => handle_spot_order_submit_success(
                        client_order_id,
                        report.venue_order_id,
                    ),
                    Err(e) => {
                        let http_error = e.downcast_ref::<BinanceSpotHttpError>();
                        let failure = http_error.map_or_else(
                            || CommandFailure::Ambiguous(e.to_string()),
                            classify_spot_http_submit_failure,
                        );

                        match failure {
                            CommandFailure::Ambiguous(reason) => {
                                log::warn!(
                                    "Ambiguous submit failure for {client_order_id}, awaiting reconciliation: {reason}"
                                );
                            }
                            CommandFailure::NotSent(reason)
                            | CommandFailure::VenueRejected(reason) => {
                                let due_post_only =
                                    http_error.is_some_and(is_spot_post_only_rejection);
                                dispatch_state.cleanup_terminal(client_order_id);
                                let rejected = OrderRejected::new(
                                    trader_id,
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    account_id,
                                    format!("submit-order-error: {}", sanitize_reason(&reason))
                                        .into(),
                                    UUID4::new(),
                                    ts_init,
                                    clock.get_time_ns(),
                                    false,
                                    due_post_only,
                                );
                                event_emitter.send_order_event(OrderEventAny::Rejected(rejected));
                            }
                        }
                        return Err(e);
                    }
                }
                Ok(())
            });
        }

        Ok(())
    }

    fn cancel_order_internal(&self, cmd: &CancelOrder) {
        let event_emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;
        let command = cmd.clone();
        let prefer_client_order_id = self
            .dispatch_state
            .order_identities
            .contains_key(&cmd.client_order_id);

        if self.ws_order_transport_active() {
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let dispatch_state = self.dispatch_state.clone();
            let params = build_cancel_order_params(&command, prefer_client_order_id);

            // Pre-register before sending to avoid response racing the insert
            let request_id = ws_client.next_request_id();
            dispatch_state.pending_requests.insert(
                request_id.clone(),
                PendingRequest {
                    command_id: Some(command.command_id),
                    client_order_id: command.client_order_id,
                    venue_order_id: command.venue_order_id,
                    operation: PendingOperation::Cancel,
                },
            );

            let http_client = self.http_client.clone();
            self.spawn_task("cancel_order_ws", async move {
                let mut params = params;

                let _ = http_client
                    .inner()
                    .resolve_cancel_order(&mut params)
                    .await
                    .inspect_err(|e| {
                        dispatch_state.pending_requests.remove(&request_id);
                        let ts_now = clock.get_time_ns();

                        let mut rejected = OrderCancelDenied::new(
                            trader_id,
                            command.strategy_id,
                            command.instrument_id,
                            command.client_order_id,
                            format!(
                                "cancel identity lookup failed before submission: {}",
                                sanitize_reason(&e.to_string())
                            )
                            .into(),
                            UUID4::new(),
                            ts_now,
                            ts_now,
                            command.venue_order_id,
                            Some(account_id),
                        );
                        rejected.causation_id = Some(command.command_id);
                        event_emitter.send_order_event(OrderEventAny::CancelDenied(rejected));
                    })?;

                let result = ws_client
                    .cancel_order_with_id(request_id.clone(), params)
                    .await;

                if let Err(e) = result {
                    dispatch_state.pending_requests.remove(&request_id);
                    log::warn!(
                        "WS cancel request failed for {}, awaiting reconciliation: {e}",
                        command.client_order_id
                    );
                    anyhow::bail!("WS cancel order failed: {e}");
                }
                Ok(())
            });
        } else {
            let http_client = self.http_client.clone();
            let dispatch_state = self.dispatch_state.clone();
            let lifecycle_lock = self.lifecycle_lock.clone();
            log::debug!("WS trading not active, falling back to HTTP for cancel_order");

            self.spawn_task("cancel_order_http", async move {
                let result = http_client
                    .cancel_order_responses(
                        command.instrument_id,
                        if prefer_client_order_id { None } else { command.venue_order_id },
                        Some(command.client_order_id),
                    )
                    .await;

                match result {
                    Ok((venue_order_id, order_list)) => {
                        let untracked = dispatch_http_cancel(
                            &command,
                            venue_order_id,
                            order_list,
                            &event_emitter,
                            &dispatch_state,
                            &lifecycle_lock,
                            clock.get_time_ns(),
                        )?;
                        reconcile_canceled_list_orders(untracked, &http_client, &event_emitter).await;
                    }
                    Err(e) => {
                        let failure = e.downcast_ref::<BinanceSpotHttpError>().map_or_else(
                            || CommandFailure::Ambiguous(e.to_string()),
                            classify_spot_http_failure,
                        );

                        match failure {
                            CommandFailure::Ambiguous(reason) => {
                                log::warn!(
                                    "Ambiguous cancel failure for {}, awaiting reconciliation: {reason}",
                                    command.client_order_id
                                );
                            }
                            CommandFailure::NotSent(reason) => {
                                let ts_now = clock.get_time_ns();

                                let mut rejected_event = OrderCancelDenied::new(
                                    trader_id,
                                    command.strategy_id,
                                    command.instrument_id,
                                    command.client_order_id,
                                    format!("cancel-order-error: {}", sanitize_reason(&reason))
                                        .into(),
                                    UUID4::new(),
                                    ts_now,
                                    ts_now,
                                    command.venue_order_id,
                                    Some(account_id),
                                );
                            rejected_event.causation_id = Some(command.command_id);
                                event_emitter
                                    .send_order_event(OrderEventAny::CancelDenied(rejected_event));
                            }
                            CommandFailure::VenueRejected(reason) => {
                                let ts_now = clock.get_time_ns();

                                let mut rejected_event = OrderCancelRejected::new(
                                    trader_id,
                                    command.strategy_id,
                                    command.instrument_id,
                                    command.client_order_id,
                                    format!("cancel-order-error: {}", sanitize_reason(&reason))
                                        .into(),
                                    UUID4::new(),
                                    ts_now,
                                    ts_now,
                                    false,
                                    command.venue_order_id,
                                    Some(account_id),
                                );
        rejected_event.causation_id = Some(command.command_id);
                                event_emitter
                                    .send_order_event(OrderEventAny::CancelRejected(rejected_event));
                            }
                        }
                        return Err(e);
                    }
                }
                Ok(())
            });
        }
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        crate::common::execution::spawn_task(&self.pending_tasks, description, fut);
    }

    fn begin_generation_shutdown(&self) {
        if let Some(client) = self.ws_trading_client.as_ref() {
            client.mark_user_data_inactive();
            client.begin_shutdown();
        }

        if let Some(client) = self.ws_user_data_client.lock().as_ref() {
            client.mark_user_data_inactive();
            client.begin_shutdown();
        }

        self.core.set_disconnected();
        self.abort_session_tasks();
        self.abort_pending_tasks();
    }

    fn abort_pending_tasks(&self) {
        crate::common::execution::abort_pending_tasks(&self.pending_tasks);
    }

    fn abort_session_tasks(&self) {
        self.session_tasks.begin_shutdown();
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        crate::common::execution::await_pending_tasks(&self.pending_tasks).await
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Binance Spot session tasks: {e}"))?;
        Ok(())
    }

    async fn ws_setup_failure(
        &mut self,
        mut ws_trading: BinanceSpotWsTradingClient,
        reason: String,
    ) -> anyhow::Error {
        ws_trading.mark_user_data_inactive();
        log::debug!("{reason}; Binance Spot private user data is required for execution");

        self.abort_session_tasks();

        if let Err(e) = ws_trading.disconnect().await {
            log::warn!("Failed to stop Binance Spot trading WebSocket after setup failure: {e}");
        }
        self.disconnect_us_user_data().await;

        if let Err(e) = self.await_session_tasks().await {
            log::warn!("Failed to drain Binance Spot session tasks after setup failure: {e}");
        }
        self.ws_trading_client = Some(ws_trading);
        anyhow::anyhow!(reason)
    }

    async fn connect_us_user_data(&mut self) -> anyhow::Result<()> {
        let (api_key, api_secret) = self
            .us_credentials
            .clone()
            .context("Binance US user data credentials are unavailable")?;
        let response = self
            .http_client
            .inner()
            .create_listen_key()
            .await
            .context("failed to create Binance US listen key")?;
        let listen_key = response.into_listen_key();
        self.listen_key = Some(listen_key.clone());
        let url = get_spot_user_stream_url(
            self.config.base_url_ws.as_deref(),
            listen_key.expose_secret(),
        );
        let mut ws_user_data = BinanceSpotWsTradingClient::new(
            Some(url),
            api_key.expose_secret().to_owned(),
            api_secret.expose_secret().to_owned(),
            Some(BINANCE_WS_HEARTBEAT_SECS),
            self.config.transport_backend,
        )
        .with_proxy(
            self.config
                .proxy_url
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
        )
        .with_socket_control(self.socket_factory.control("binance-spot-user-streams"));
        *self.ws_user_data_client.lock() = Some(ws_user_data.clone());
        ws_user_data
            .connect()
            .await
            .context("failed to connect Binance US user data stream")?;

        let ws_clone = ws_user_data.clone();
        let emitter = self.emitter.clone();
        let account_id = self.core.account_id;
        let clock = self.clock;
        let http_client = self.http_client.clone();
        let dispatch_state = self.dispatch_state.clone();
        let lifecycle_lock = self.lifecycle_lock.clone();
        let treat_expired_as_canceled = self.config.treat_expired_as_canceled;
        let ws_authenticated = self.ws_authenticated.clone();
        let ws_user_data_subscribed = self.ws_user_data_subscribed.clone();
        let (setup_error_tx, _setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = self.dispatch_state.seen_trade_ids();
        let task_spawner = self
            .session_tasks
            .spawner()
            .context("Binance Spot session task admission is closed")?;

        let future = async move {
            while let Some(message) = ws_clone.recv().await {
                if matches!(&message, BinanceSpotWsTradingMessage::Reconnected) {
                    ws_clone.mark_user_data_active();
                }
                let _lifecycle_guard = lifecycle_lock.lock();
                dispatch_ws_trading_message(
                    message,
                    &emitter,
                    &http_client,
                    account_id,
                    treat_expired_as_canceled,
                    clock,
                    &dispatch_state,
                    &ws_authenticated,
                    &ws_user_data_subscribed,
                    &setup_error_tx,
                    &seen_trade_ids,
                    &task_spawner,
                );
            }

            log::debug!("Data dispatch loop ended");
        };
        let dispatch = self
            .session_tasks
            .spawn_named("binance-spot-user-data-dispatch", future)?;
        self.ws_user_data_dispatch = Some(dispatch);

        let keepalive_http = self.http_client.clone();
        let keepalive_key = listen_key.clone();

        if let Err(e) = self.session_tasks.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30 * 60));
            interval.tick().await;

            loop {
                interval.tick().await;

                if let Err(e) = keepalive_http
                    .inner()
                    .extend_listen_key(keepalive_key.expose_secret())
                    .await
                {
                    log::warn!("Binance US listen key keepalive failed: {e}");
                }
            }
        }) {
            return Err(e.into());
        }

        ws_user_data.mark_user_data_active();
        *self.ws_user_data_client.lock() = Some(ws_user_data);
        Ok(())
    }

    async fn disconnect_us_user_data(&mut self) {
        let mut client_drained = true;
        let client = self.ws_user_data_client.lock().clone();

        if let Some(mut client) = client {
            client.mark_user_data_inactive();
            if let Err(e) = client.disconnect().await {
                client_drained = false;
                self.shutdown_errors.push(format!(
                    "failed to stop Binance US user data WebSocket: {e}"
                ));
            }
        }

        if client_drained {
            *self.ws_user_data_client.lock() = None;
        }

        if let Some(listen_key) = self.listen_key.clone() {
            match self
                .http_client
                .inner()
                .close_listen_key(listen_key.expose_secret())
                .await
            {
                Ok(())
                    if self.listen_key.as_ref().map(SecretString::expose_secret)
                        == Some(listen_key.expose_secret()) =>
                {
                    self.listen_key = None;
                }
                Ok(()) => {}
                Err(e) => self
                    .shutdown_errors
                    .push(format!("failed to close Binance US listen key: {e}")),
            }
        }
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        if let Some(client) = self.ws_trading_client.as_ref() {
            client.mark_user_data_inactive();
            client.begin_shutdown();
        }

        if let Some(client) = self.ws_user_data_client.lock().as_ref() {
            client.mark_user_data_inactive();
            client.begin_shutdown();
        }

        self.abort_session_tasks();
        self.abort_pending_tasks();

        if let Some(ref mut ws_trading) = self.ws_trading_client
            && let Err(e) = ws_trading.disconnect().await
        {
            self.shutdown_errors
                .push(format!("trading WebSocket shutdown failed: {e}"));
        }
        self.disconnect_us_user_data().await;

        let (session_result, pending_result) =
            tokio::join!(self.await_session_tasks(), self.await_pending_tasks());
        self.core.set_disconnected();

        if let Err(e) = session_result {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = pending_result {
            self.shutdown_errors.push(e.to_string());
        }

        if !self.shutdown_errors.is_empty() {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Binance Spot shutdown failed: {}", errors.join("; "));
        }
        Ok(())
    }
}

impl BinanceSpotExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http_client = self.http_client.clone();
        let config = self.config.clone();
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&http_client, &config, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(
        http_client: &BinanceSpotHttpClient,
        config: &BinanceExecutionClientConfig,
        instrument: InstrumentAny,
    ) {
        let InstrumentAny::CurrencyPair(pair) = &instrument else {
            return;
        };

        if pair.id.venue != *BINANCE_VENUE {
            return;
        }

        let Ok(selector) =
            BinanceInstrumentSelector::new(&config.instrument_provider, config.product_type)
        else {
            return;
        };

        if selector.includes(
            pair.id,
            pair.raw_symbol.as_str(),
            pair.base_currency.code.as_str(),
            pair.quote_currency.code.as_str(),
            None,
        ) {
            http_client.cache_execution_instrument(instrument);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for BinanceSpotExecutionClient {
    fn is_connected(&self) -> bool {
        self.core.is_connected()
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *BINANCE_VENUE
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(&self.http_client, &self.config, instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    // Spot position reports are empty, so an absent report is not evidence of a flat position
    fn provides_bulk_position_coverage(&self, _instrument_id: InstrumentId) -> bool {
        false
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.is_connected() && self.session_tasks.is_open() && self.pending_tasks.is_open()
        {
            return Ok(());
        }

        if !self.pending_tasks.is_open() || !self.session_tasks.is_open() {
            self.teardown_partial_connect().await?;
        }

        if !self.pending_tasks.is_open() {
            self.await_pending_tasks().await?;
            self.pending_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start Binance Spot task generation: {e}")
            })?;
        }

        if !self.session_tasks.is_open() {
            self.await_session_tasks().await?;
            self.session_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start Binance Spot session generation: {e}")
            })?;
        }
        let ws_trading_client = self.ws_trading_client.clone();
        let ws_user_data_client = Arc::clone(&self.ws_user_data_client);
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                if let Some(client) = ws_trading_client {
                    client.begin_shutdown();
                }

                if let Some(client) = ws_user_data_client.lock().as_ref() {
                    client.begin_shutdown();
                }
            });

        let ws_setup_timeout = Duration::from_millis(self.config.ws_trading_setup_timeout_ms);

        // Load instruments if not already done
        if !self.core.instruments_initialized() {
            let instruments = self
                .http_client
                .request_instruments_with_config(&self.config.instrument_provider, self.config.us)
                .await
                .context("failed to request Binance Spot instruments")?;

            if instruments.is_empty() {
                log::warn!("No instruments returned for Binance Spot");
            } else {
                log::debug!("Loaded {} Spot instruments", instruments.len());
            }

            self.core.set_instruments_initialized();
        }

        self.restore_active_orders();

        // Request initial account state
        let account_state = self
            .refresh_account_state()
            .await
            .context("failed to request Binance account state")?;

        if !account_state.balances.is_empty() {
            log::debug!(
                "Received account state with {} balance(s)",
                account_state.balances.len()
            );
        }

        self.emitter.send_account_state(account_state);

        // Wait for account to be registered in cache before completing connect
        crate::common::execution::await_account_registered(&self.core, self.core.account_id, 30.0)
            .await?;

        let session_result = async {
        if self.config.us {
            self.connect_us_user_data().await?;
        }

        if let Some(mut ws_trading) = self.ws_trading_client.clone() {
            match ws_trading.connect().await {
                Ok(()) => {
                    log::debug!("Connected to Binance Spot WS trading API");

                    let ws_trading_clone = ws_trading.clone();
                    let emitter = self.emitter.clone();
                    let account_id = self.core.account_id;
                    let clock = self.clock;
                    let http_client = self.http_client.clone();
                    let dispatch_state = self.dispatch_state.clone();
                    let lifecycle_lock = self.lifecycle_lock.clone();
                    let treat_expired_as_canceled = self.config.treat_expired_as_canceled;
                    let ws_authenticated = self.ws_authenticated.clone();
                    let ws_user_data_subscribed = self.ws_user_data_subscribed.clone();
                    let (ws_setup_error_tx, mut ws_setup_error_rx) =
                        tokio::sync::mpsc::unbounded_channel();
                    let seen_trade_ids = self.dispatch_state.seen_trade_ids();
                    let task_spawner = self
                        .session_tasks
                        .spawner()
                        .context("Binance Spot session task admission is closed")?;

                    let future = async move {
                        let mut resubscribing = false;

                        loop {
                            match ws_trading_clone.recv().await {
                                Some(msg) => {
                                    match &msg {
                                        BinanceSpotWsTradingMessage::Reconnected => {
                                            ws_trading_clone.mark_user_data_inactive();
                                            resubscribing = true;
                                            if let Err(e) = ws_trading_clone.session_logon().await {
                                                resubscribing = false;
                                                log::error!(
                                                    "Failed to re-authenticate Binance Spot user data stream: {e}"
                                                );
                                            }
                                        }
                                        BinanceSpotWsTradingMessage::Authenticated if resubscribing => {
                                            if let Err(e) =
                                                ws_trading_clone.subscribe_user_data().await
                                            {
                                                resubscribing = false;
                                                log::error!(
                                                    "Failed to resubscribe Binance Spot user data stream: {e}"
                                                );
                                            }
                                            continue;
                                        }
                                        BinanceSpotWsTradingMessage::UserDataSubscribed { .. } => {
                                            let was_resubscribing = resubscribing;
                                            resubscribing = false;
                                            ws_trading_clone.mark_user_data_active();

                                            if was_resubscribing {
                                                continue;
                                            }
                                        }
                                        BinanceSpotWsTradingMessage::AuthenticationRejected(reason)
                                            if resubscribing =>
                                        {
                                            log::warn!(
                                                "Binance Spot reconnect authentication failed; retrying: {reason}"
                                            );
                                            tokio::time::sleep(WS_RECONNECT_SETUP_RETRY_DELAY).await;

                                            if let Err(e) = ws_trading_clone.session_logon().await {
                                                resubscribing = false;
                                                log::error!(
                                                    "Failed to retry Binance Spot reconnect authentication: {e}"
                                                );
                                            }
                                            continue;
                                        }
                                        BinanceSpotWsTradingMessage::UserDataSubscriptionRejected(reason)
                                            if resubscribing =>
                                        {
                                            log::warn!(
                                                "Binance Spot reconnect user data subscription failed; retrying: {reason}"
                                            );
                                            tokio::time::sleep(WS_RECONNECT_SETUP_RETRY_DELAY).await;

                                            if let Err(e) =
                                                ws_trading_clone.subscribe_user_data().await
                                            {
                                                resubscribing = false;
                                                log::error!(
                                                    "Failed to retry Binance Spot user data subscription: {e}"
                                                );
                                            }
                                            continue;
                                        }
                                        _ => {}
                                    }

                                    let _lifecycle_guard = lifecycle_lock.lock();
                                    dispatch_ws_trading_message(
                                        msg,
                                        &emitter,
                                        &http_client,
                                        account_id,
                                        treat_expired_as_canceled,
                                        clock,
                                        &dispatch_state,
                                        &ws_authenticated,
                                        &ws_user_data_subscribed,
                                        &ws_setup_error_tx,
                                        &seen_trade_ids,
                                        &task_spawner,
                                    );
                                }
                                None => {
                                    log::debug!("WS trading dispatch loop ended");
                                    break;
                                }
                            }
                        }
                    };
                    let dispatch = self
                        .session_tasks
                        .spawn_named("binance-spot-trading-dispatch", future)?;
                    self.ws_trading_dispatch = Some(dispatch);

                    if let Err(e) = ws_trading.session_logon().await {
                        let reason = format!("WS session logon failed: {e}");
                        return Err(self.ws_setup_failure(ws_trading, reason).await);
                    } else {
                        let auth_result = wait_for_ws_setup_response(
                            ws_setup_timeout,
                            self.ws_authenticated.notified(),
                            &mut ws_setup_error_rx,
                            "WS session authentication timed out",
                        )
                        .await;

                        if let Err(e) = auth_result {
                            return Err(self.ws_setup_failure(ws_trading, e.to_string()).await);
                        } else if let Err(e) = ws_trading.subscribe_user_data().await {
                            let reason = format!("WS user data subscribe failed: {e}");
                            return Err(self.ws_setup_failure(ws_trading, reason).await);
                        } else {
                            let subscribe_result = wait_for_ws_setup_response(
                                ws_setup_timeout,
                                self.ws_user_data_subscribed.notified(),
                                &mut ws_setup_error_rx,
                                "WS user data subscription timed out",
                            )
                            .await;

                            if let Err(e) = subscribe_result {
                                return Err(self.ws_setup_failure(ws_trading, e.to_string()).await);
                            } else {
                                self.ws_trading_client = Some(ws_trading);
                            }
                        }
                    }
                }
                Err(e) => {
                    let reason = format!("Failed to connect WS trading API: {e}");
                    return Err(self.ws_setup_failure(ws_trading, reason).await);
                }
            }
        }

        let refresh_mins = self.config.update_instruments_interval_mins;
        if refresh_mins > 0 {
            let http_client = self.http_client.clone();
            let provider = self.config.instrument_provider.clone();
            let us = self.config.us;

            self.session_tasks.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(refresh_mins.saturating_mul(60)));
                interval.tick().await;

                loop {
                    interval.tick().await;

                    match http_client
                        .request_instruments_with_config(&provider, us)
                        .await
                    {
                        Ok(instruments) => log::debug!(
                            "Refreshed Binance Spot execution instruments: count={}",
                            instruments.len()
                        ),
                        Err(e) => {
                            log::warn!("Binance Spot execution instrument refresh failed: {e}");
                        }
                    }
                }
            })?;
        }

        Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Binance Spot startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        setup_guard.disarm();
        self.core.set_connected();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;
        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        self.update_account_state();
        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        log::debug!("query_order: client_order_id={}", cmd.client_order_id);

        let http_client = self.http_client.clone();
        let command = cmd;
        let event_emitter = self.emitter.clone();
        let account_id = self.core.account_id;
        let treat_expired_as_canceled = self.config.treat_expired_as_canceled;

        self.spawn_task("query_order", async move {
            let result = http_client
                .request_order_status_report(
                    account_id,
                    command.instrument_id,
                    command.venue_order_id,
                    Some(command.client_order_id),
                )
                .await;

            match result {
                Ok(Some(mut report)) => {
                    normalize_spot_order_status_report(&mut report, treat_expired_as_canceled);
                    event_emitter.send_order_status_report(report);
                }
                Ok(None) => log::debug!(
                    "No order status report returned: client_order_id={}",
                    command.client_order_id
                ),
                Err(e) => log::warn!("Failed to query order status: {e}"),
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

        if self.core.is_started() {
            return Ok(());
        }

        self.emitter.set_sender(get_exec_event_sender());
        self.core.set_started();

        // Spawn instrument bootstrap task
        let http_client = self.http_client.clone();
        let provider = self.config.instrument_provider.clone();
        let us = self.config.us;

        self.session_tasks.spawn(async move {
            match http_client
                .request_instruments_with_config(&provider, us)
                .await
            {
                Ok(instruments) => {
                    if instruments.is_empty() {
                        log::warn!("No instruments returned for Binance Spot");
                    } else {
                        log::debug!("Instruments initialized");
                    }
                }
                Err(e) => {
                    log::warn!("Failed to request Binance Spot instruments: {e}");
                }
            }
        })?;

        log::info!(
            "Started: client_id={}, account_id={}, account_type={:?}, environment={:?}, product_type={:?}",
            self.core.client_id,
            self.core.account_id,
            self.core.account_type,
            self.config.environment,
            self.config.product_type,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        let was_started = self.core.is_started();
        self.core.set_stopped();
        self.begin_generation_shutdown();

        if was_started {
            log::info!("Stopped: client_id={}", self.core.client_id);
        }
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        self.begin_generation_shutdown();
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        self.begin_generation_shutdown();
        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client.collect_order_status_report(&command).await },
            Ok,
        ))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client.collect_order_status_reports(&command).await },
            Ok,
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        Some(ExecutionReportTask::new(
            async move { client.collect_fill_reports(command).await },
            Ok,
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.report_client().collect_order_status_report(cmd).await
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.report_client().collect_order_status_reports(cmd).await
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.report_client().collect_fill_reports(cmd).await
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        // Spot trading doesn't have positions in the traditional sense
        // Returns empty for spot, could be extended for margin positions
        crate::common::execution::log_report_receipt(
            0,
            "PositionStatusReport",
            cmd.log_receipt_level,
        );
        Ok(Vec::new())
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
            .map(|lookback| ts_now.saturating_sub(lookback));

        let order_cmd = GenerateOrderStatusReportsBuilder::default()
            .log_receipt_level(LogLevel::Off)
            .ts_init(ts_now)
            .open_only(true)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let position_cmd = GeneratePositionStatusReportsBuilder::default()
            .log_receipt_level(LogLevel::Off)
            .ts_init(ts_now)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let (order_reports, position_reports) = tokio::try_join!(
            self.generate_order_status_reports(&order_cmd),
            self.generate_position_status_reports(&position_cmd),
        )?;

        let mut instrument_ids: Vec<_> = order_reports
            .iter()
            .map(|report| report.instrument_id)
            .collect();

        {
            let cache = self.core.cache();
            instrument_ids.extend(cache.external_order_claim_instrument_ids(None));
            instrument_ids.extend(
                cache
                    .positions_open(
                        Some(&BINANCE_VENUE),
                        None,
                        None,
                        Some(&self.core.account_id),
                        None,
                    )
                    .into_iter()
                    .map(|position| position.instrument_id),
            );
            instrument_ids.extend(
                cache
                    .orders_open(
                        Some(&BINANCE_VENUE),
                        None,
                        None,
                        Some(&self.core.account_id),
                        None,
                    )
                    .into_iter()
                    .chain(cache.orders_inflight(
                        Some(&BINANCE_VENUE),
                        None,
                        None,
                        Some(&self.core.account_id),
                        None,
                    ))
                    .map(|order| order.instrument_id())
                    .filter(|instrument_id| {
                        self.http_client
                            .get_instrument(&instrument_id.symbol.inner())
                            .is_some_and(|instrument| instrument.id() == *instrument_id)
                    }),
            );
        }

        let selector = BinanceInstrumentSelector::new(
            &self.config.instrument_provider,
            self.config.product_type,
        )?;

        instrument_ids.extend(
            self.http_client
                .instrument_ids_reconciliation()
                .into_iter()
                .filter(|id| selector.is_explicit(*id, id.symbol.as_str())),
        );

        {
            let cache = self.core.cache();
            instrument_ids.retain(|id| {
                id.venue == *BINANCE_VENUE
                    && !self.config.instrument_provider.excludes(*id)
                    && cache.instrument(id).is_none_or(|instrument| {
                        matches!(instrument, InstrumentAny::CurrencyPair(_))
                    })
            });
        }

        instrument_ids.sort_unstable();
        instrument_ids.dedup();

        let mut order_reports: IndexMap<_, _> = order_reports
            .into_iter()
            .map(|report| (report.venue_order_id, report))
            .collect();
        let mut reports_complete = true;
        let mut fill_reports = Vec::new();

        for instrument_id in instrument_ids {
            if self
                .http_client
                .get_instrument(&instrument_id.symbol.inner())
                .is_none_or(|instrument| instrument.id() != instrument_id)
            {
                log::warn!("Cannot recover Binance Spot history for unresolved {instrument_id}");
                reports_complete = false;
                continue;
            }

            match self
                .http_client
                .request_order_history(self.core.account_id, instrument_id, start, ts_now)
                .await
            {
                Ok(mut history) => {
                    normalize_spot_order_status_reports(
                        &mut history,
                        self.config.treat_expired_as_canceled,
                    );
                    crate::common::execution::merge_order_history(
                        &mut order_reports,
                        history,
                        start,
                        ts_now,
                    );
                }
                Err(e) => {
                    log::warn!("Failed to recover Binance Spot history for {instrument_id}: {e}");
                    reports_complete = false;
                }
            }

            let fill_cmd = GenerateFillReportsBuilder::default()
                .log_receipt_level(LogLevel::Off)
                .ts_init(ts_now)
                .instrument_id(Some(instrument_id))
                .start(start)
                .end(start.map(|_| ts_now))
                .build()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            fill_reports.extend(self.generate_fill_reports(fill_cmd).await?);
        }

        log::info!("Received {} OrderStatusReports", order_reports.len());
        log::info!("Received {} FillReports", fill_reports.len());
        log::info!("Received {} PositionReports", position_reports.len());

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *BINANCE_VENUE,
            ts_now,
            None,
        );

        let cache = self.core.cache();

        let reports_complete = reports_complete
            && fill_reports.iter().all(|fill| {
                order_reports.contains_key(&fill.venue_order_id)
                    || cache
                        .client_order_id(&fill.venue_order_id)
                        .and_then(|client_order_id| cache.order(client_order_id))
                        .is_some_and(|order| {
                            order.instrument_id() == fill.instrument_id
                                && order.account_id() == Some(fill.account_id)
                                && order.order_side() == fill.order_side
                        })
            });

        mass_status.set_report_window(Some(start.unwrap_or_default()), reports_complete);
        self.dispatch_state
            .restore_terminal_fills(&order_reports, &fill_reports);
        mass_status.add_order_reports(order_reports.into_values().collect());
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        Ok(Some(mass_status))
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;
        if order.is_closed() {
            let client_order_id = order.client_order_id();
            log::warn!("Cannot submit closed order {client_order_id}");
            return Ok(());
        }

        if let Err(reason) = validate_order(&order, self.config.use_gtd) {
            self.emitter.emit_order_denied(&order, &reason.to_string());
            return Ok(());
        }

        self.ensure_ws_user_data_active()?;

        let params = if self.ws_order_transport_active() {
            match build_new_order_params(
                &order,
                order.client_order_id(),
                order.is_post_only(),
                order.is_quote_quantity(),
                self.config.use_gtd,
            ) {
                Ok(params) => Some(params),
                Err(e) => {
                    let reason = OrderDeniedReason::ValidationFailed {
                        detail: e.to_string(),
                    };

                    self.emitter.emit_order_denied(&order, &reason.to_string());
                    return Ok(());
                }
            }
        } else {
            None
        };

        log::debug!("OrderSubmitted client_order_id={}", order.client_order_id());
        self.emitter.emit_order_submitted(&order);

        self.submit_order_internal(&cmd, params)
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        if cmd.order_list.client_order_ids.is_empty() {
            log::debug!("submit_order_list called with empty order list");
            return Ok(());
        }

        self.ensure_ws_user_data_active()?;

        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        if let Some(reason) = orders
            .iter()
            .find_map(|order| validate_order(order, self.config.use_gtd).err())
        {
            let reason = reason.to_string();
            for order in &orders {
                self.emitter.emit_order_denied(order, &reason);
            }

            return Ok(());
        }

        if let Some(order) = orders.iter().find(|order| order.is_closed()) {
            let reason = format!("Cannot submit closed order {}", order.client_order_id());
            for order in &orders {
                self.emitter.emit_order_denied(order, &reason);
            }
            return Ok(());
        }

        let params = match build_spot_order_list_params(
            cmd.order_list.id.as_ref(),
            &orders,
            self.config.use_gtd,
        ) {
            Ok(request) => request,
            Err(reason) => {
                for order in &orders {
                    self.emitter.emit_order_denied(order, &reason);
                }
                return Ok(());
            }
        };

        for order in &orders {
            self.dispatch_state.order_identities.insert(
                order.client_order_id(),
                OrderIdentity {
                    instrument_id: order.instrument_id(),
                    strategy_id: order.strategy_id(),
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    price: order.price(),
                    quantity: order.quantity(),
                    is_quote_quantity: order.is_quote_quantity(),
                    venue_position_id: None,
                },
            );
            self.emitter.emit_order_submitted(order);
        }

        let event_emitter = self.emitter.clone();
        let account_id = self.core.account_id;
        let clock = self.clock;
        let http_client = self.http_client.clone();
        let dispatch_state = self.dispatch_state.clone();

        let lifecycle_lock = self.lifecycle_lock.clone();
        self.spawn_task("submit_order_list_http", async move {
            if let Err(e) = submit_spot_order_list(&http_client, &params).await {
                let _lifecycle_guard = lifecycle_lock.lock();
                handle_spot_order_list_submit_error(
                    &event_emitter,
                    &dispatch_state,
                    account_id,
                    clock,
                    &orders,
                    e,
                )?;
            }

            Ok(())
        });

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        // Binance Spot uses cancel-replace for order modification, which requires
        // the full order specification (side, type, time_in_force). Since ModifyOrder
        // doesn't include these fields, we need to look up the original order from cache.
        let order = self
            .core
            .cache()
            .order(&cmd.client_order_id)
            .map(|o| o.clone());

        let order = match order_to_modify(order, &cmd) {
            Ok(order) => order,
            Err(reason) => {
                log::warn!("Cannot modify order {}: {reason}", cmd.client_order_id);
                let ts_init = self.clock.get_time_ns();

                let mut rejected_event = OrderModifyDenied::new(
                    self.core.trader_id,
                    cmd.strategy_id,
                    cmd.instrument_id,
                    cmd.client_order_id,
                    reason.into(),
                    UUID4::new(),
                    ts_init, // no venue timestamp, rejected locally
                    ts_init,
                    cmd.venue_order_id,
                    Some(self.core.account_id),
                );

                rejected_event.causation_id = Some(cmd.command_id);

                self.emitter
                    .send_order_event(OrderEventAny::ModifyDenied(rejected_event));
                return Ok(());
            }
        };

        let event_emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;

        let order_side = order.order_side();
        let order_type = order.order_type();
        let time_in_force = order.time_in_force();
        let quantity = cmd.quantity.unwrap_or_else(|| order.quantity());
        let use_gtd = self.config.use_gtd;
        let dispatch_state = self.dispatch_state.clone();

        if self.ws_order_transport_active() {
            let command = cmd;
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let cancel_id = cancel_replace_cancel_id();
            dispatch_state.insert_cancel_replace(cancel_id.clone());
            let params = build_cancel_replace_params(
                &command,
                &order,
                quantity,
                use_gtd,
                cancel_id.clone(),
            )?;

            if let Some(venue_order_id) = command.venue_order_id {
                dispatch_state.begin_replace(command.client_order_id, venue_order_id);
            }

            // Pre-register before sending to avoid response racing the insert
            let request_id = ws_client.next_request_id();
            dispatch_state.pending_requests.insert(
                request_id.clone(),
                PendingRequest {
                    command_id: Some(command.command_id),
                    client_order_id: command.client_order_id,
                    venue_order_id: command.venue_order_id,
                    operation: PendingOperation::Modify,
                },
            );
            dispatch_state
                .cancel_replace_request_ids
                .insert(request_id.clone(), cancel_id.clone());

            let http_client = self.http_client.clone();
            self.spawn_task("modify_order_ws", async move {
                let mut params = params;
                http_client
                    .inner()
                    .resolve_cancel_replace(&mut params)
                    .await
                    .inspect_err(|e| {
                        dispatch_state.pending_requests.remove(&request_id);
                        dispatch_state
                            .cancel_replace_request_ids
                            .remove(&request_id);
                        handle_http_modify_failure(
                            &anyhow::anyhow!(BinanceSpotHttpError::ValidationError(e.to_string())),
                            &command,
                            &cancel_id,
                            &event_emitter,
                            &dispatch_state,
                            account_id,
                            clock.get_time_ns(),
                        );
                    })?;

                let result = ws_client
                    .cancel_replace_order_with_id(request_id.clone(), params)
                    .await;

                if let Err(e) = result {
                    dispatch_state.pending_requests.remove(&request_id);
                    dispatch_state
                        .cancel_replace_request_ids
                        .remove(&request_id);
                    log::warn!(
                        "WS modify request failed for {}, awaiting reconciliation: {e}",
                        command.client_order_id
                    );
                    anyhow::bail!("WS modify order failed: {e}");
                }
                Ok(())
            });
        } else {
            let command = cmd;
            let http_client = self.http_client.clone();
            log::debug!("WS trading not active, falling back to HTTP for modify_order");
            let dispatch_state = self.dispatch_state.clone();
            let cancel_id = cancel_replace_cancel_id();
            dispatch_state.insert_cancel_replace(cancel_id.clone());

            if let Some(venue_order_id) = command.venue_order_id {
                dispatch_state.begin_replace(command.client_order_id, venue_order_id);
            }

            self.spawn_task("modify_order_http", async move {
                let result = match command.venue_order_id {
                    Some(venue_order_id) => {
                        http_client
                            .modify_order(
                                account_id,
                                command.instrument_id,
                                venue_order_id,
                                command.client_order_id,
                                order_side,
                                order_type,
                                quantity,
                                time_in_force,
                                command.price,
                                use_gtd,
                                &cancel_id,
                            )
                            .await
                    }
                    None => Err(anyhow::anyhow!(BinanceSpotHttpError::ValidationError(
                        "venue_order_id required for modify".to_string()
                    ))),
                };

                match result {
                    Ok(report) => {
                        let Some(price) = report.price else {
                            anyhow::bail!("Spot replacement response has no price");
                        };

                        if dispatch_state.record_order_update(
                            command.client_order_id,
                            report.venue_order_id,
                            report.quantity,
                            price,
                            report.trigger_price,
                        ) != Some(true)
                        {
                            return Ok(());
                        }
                        let ts_now = clock.get_time_ns();
                        let updated_event = OrderUpdated::new(
                            trader_id,
                            command.strategy_id,
                            command.instrument_id,
                            command.client_order_id,
                            report.quantity,
                            UUID4::new(),
                            ts_now,
                            ts_now,
                            false,
                            Some(report.venue_order_id),
                            Some(account_id),
                            report.price,
                            None,  // trigger_price
                            None,  // protection_price
                            false, // is_quote_quantity
                        );
                        event_emitter.send_order_event(OrderEventAny::Updated(updated_event));
                    }
                    Err(e) => {
                        handle_http_modify_failure(
                            &e,
                            &command,
                            &cancel_id,
                            &event_emitter,
                            &dispatch_state,
                            account_id,
                            clock.get_time_ns(),
                        );
                        return Err(e);
                    }
                }
                Ok(())
            });
        }

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        self.cancel_order_internal(&cmd);
        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        if cmd.order_side.is_some() {
            // Cancel-all has no side parameter
            let cancels: Vec<CancelOrder> = {
                let cache = self.core.cache();
                cache
                    .orders_open(None, Some(&cmd.instrument_id), None, None, cmd.order_side)
                    .into_iter()
                    .map(|order| CancelOrder {
                        trader_id: order.trader_id(),
                        client_id: cmd.client_id,
                        strategy_id: order.strategy_id(),
                        instrument_id: order.instrument_id(),
                        client_order_id: order.client_order_id(),
                        venue_order_id: order.venue_order_id(),
                        command_id: cmd.command_id,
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

        let event_emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;

        if self.ws_order_transport_active() {
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let symbol = cmd.instrument_id.symbol.to_string();
            self.spawn_task("cancel_all_orders_ws", async move {
                if let Err(e) = ws_client.cancel_all_orders(symbol).await {
                    log::error!("WS cancel_all_orders failed: {e}");
                }

                // Individual cancel confirmations dispatched via WS trading message loop
                Ok(())
            });

            return Ok(());
        }

        log::debug!("WS trading not active, falling back to HTTP for cancel_all_orders");
        let http_client = self.http_client.clone();
        let dispatch_state = self.dispatch_state.clone();
        let lifecycle_lock = self.lifecycle_lock.clone();

        // Build strategy lookup from cache before spawning (cache is not Send)
        let strategy_lookup: AHashMap<ClientOrderId, StrategyId> = {
            let cache = self.core.cache();
            cache
                .orders_open(None, Some(&cmd.instrument_id), None, None, None)
                .into_iter()
                .map(|order| (order.client_order_id(), order.strategy_id()))
                .collect()
        };

        let command = cmd;
        self.spawn_task("cancel_all_orders_http", async move {
            let responses = http_client
                .cancel_all_order_responses(command.instrument_id)
                .await?;
            let canceled_orders = prepare_cancel_all_orders(responses)?;
            anyhow::ensure!(
                canceled_orders
                    .iter()
                    .all(|order| order.instrument_id == command.instrument_id),
                "cancel-all response contains an order for a different instrument",
            );
            let _lifecycle_guard = lifecycle_lock.lock();

            for canceled_order in canceled_orders {
                let client_order_id = canceled_order.client_order_id;

                if canceled_order.order_list_id.is_some() {
                    dispatch_order_list_canceled(
                        &canceled_order,
                        &event_emitter,
                        account_id,
                        &dispatch_state,
                        clock.get_time_ns(),
                    );
                    continue;
                }

                let strategy_id = strategy_lookup
                    .get(&client_order_id)
                    .copied()
                    .unwrap_or(command.strategy_id);

                if dispatch_state.is_terminal(&client_order_id) {
                    continue;
                }

                dispatch_state.cleanup_terminal(client_order_id);

                let canceled_event = OrderCanceled::new(
                    trader_id,
                    strategy_id,
                    command.instrument_id,
                    client_order_id,
                    UUID4::new(),
                    command.ts_init,
                    clock.get_time_ns(),
                    false,
                    Some(canceled_order.venue_order_id),
                    Some(account_id),
                    None,
                );

                event_emitter.send_order_event(OrderEventAny::Canceled(canceled_event));
            }

            Ok(())
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        if cmd.cancels.is_empty() {
            return Ok(());
        }

        // No batch cancel endpoint; fan-out preserves owning-strategy attribution
        for cancel in &cmd.cancels {
            self.cancel_order_internal(cancel);
        }

        Ok(())
    }
}

const BINANCE_SPOT_SUPPORTED_ORDER_TYPES: &[OrderType] = &[
    OrderType::Market,
    OrderType::Limit,
    OrderType::StopMarket,
    OrderType::StopLimit,
    OrderType::MarketIfTouched,
    OrderType::LimitIfTouched,
];

impl BinanceSpotExecutionClient {
    fn report_client(&self) -> SpotReportClient {
        SpotReportClient {
            clock: self.clock,
            account_id: self.core.account_id,
            http_client: self.http_client.clone(),
            config: Arc::clone(&self.config),
        }
    }
}

struct SpotReportClient {
    clock: &'static AtomicTime,
    account_id: AccountId,
    http_client: BinanceSpotHttpClient,
    config: Arc<BinanceExecutionClientConfig>,
}

impl SpotReportClient {
    async fn collect_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let Some(instrument_id) = cmd.instrument_id else {
            log::warn!("generate_order_status_report requires instrument_id: {cmd}");
            return Ok(None);
        };

        anyhow::ensure!(
            !self.config.instrument_provider.excludes(instrument_id),
            "Cannot query Binance Spot order for excluded instrument {instrument_id}"
        );

        // Convert ClientOrderId to VenueOrderId if provided (API naming quirk)
        let venue_order_id = cmd
            .venue_order_id
            .as_ref()
            .map(|id| VenueOrderId::new(id.inner()));

        let report = self
            .http_client
            .request_order_status_report(
                self.account_id,
                instrument_id,
                venue_order_id,
                cmd.client_order_id,
            )
            .await?;

        Ok(report.map(|mut report| {
            normalize_spot_order_status_report(&mut report, self.config.treat_expired_as_canceled);
            report
        }))
    }

    async fn collect_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let start_dt = cmd.start.map(|nanos| nanos.to_datetime_utc());
        let end_dt = cmd.end.map(|nanos| nanos.to_datetime_utc());

        let mut reports = self
            .http_client
            .request_order_status_reports_scoped(
                self.account_id,
                cmd.instrument_id,
                start_dt,
                end_dt,
                cmd.open_only,
                None, // limit
                Some(&self.config.instrument_provider),
            )
            .await?;

        normalize_spot_order_status_reports(&mut reports, self.config.treat_expired_as_canceled);

        crate::common::execution::log_report_receipt(
            reports.len(),
            "OrderStatusReport",
            cmd.log_receipt_level,
        );
        Ok(reports)
    }

    async fn collect_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let Some(instrument_id) = cmd.instrument_id else {
            log::warn!("generate_fill_reports requires instrument_id for Binance Spot");
            return Ok(Vec::new());
        };

        if self.config.instrument_provider.excludes(instrument_id) {
            log::debug!("Dropping out-of-scope Binance Spot report request for {instrument_id}");
            return Ok(Vec::new());
        }

        // Convert ClientOrderId to VenueOrderId if provided (API naming quirk)
        let venue_order_id = cmd
            .venue_order_id
            .as_ref()
            .map(|id| VenueOrderId::new(id.inner()));
        let requested_start_time = cmd
            .start
            .map(|start| start.as_i64() / NANOSECONDS_IN_MILLISECOND as i64);
        let requested_end_time = cmd
            .end
            .map(|end| end.as_i64() / NANOSECONDS_IN_MILLISECOND as i64);

        if let (Some(start), Some(end)) = (requested_start_time, requested_end_time) {
            anyhow::ensure!(
                start <= end,
                "fill report start time must not exceed end time"
            );
        }

        let mut reports = Vec::new();
        let mut seen_trade_ids = AHashSet::new();

        if venue_order_id.is_some() {
            let mut from_id = 0;

            loop {
                let page = self
                    .http_client
                    .request_fill_reports_with_cursor(
                        self.account_id,
                        instrument_id,
                        venue_order_id,
                        None,
                        None,
                        Some(from_id),
                        Some(ACCOUNT_TRADES_PAGE_LIMIT),
                    )
                    .await?;

                if page.is_empty() {
                    break;
                }

                let page_len = page.len();
                let max_trade_id = max_trade_id(&page)?;

                let passed_end = requested_end_time.is_some_and(|end_time| {
                    page.iter().any(|report| report_time_ms(report) > end_time)
                });

                reports.extend(page.into_iter().filter(|report| {
                    requested_start_time
                        .is_none_or(|start_time| report_time_ms(report) >= start_time)
                        && requested_end_time
                            .is_none_or(|end_time| report_time_ms(report) <= end_time)
                        && seen_trade_ids.insert(report.trade_id)
                }));

                if page_len < ACCOUNT_TRADES_PAGE_LIMIT as usize || passed_end {
                    break;
                }

                let next_from_id = max_trade_id
                    .checked_add(1)
                    .context("Binance Spot trade ID overflow during pagination")?;
                anyhow::ensure!(
                    next_from_id > from_id,
                    "Binance Spot account-trades pagination made no progress"
                );
                from_id = next_from_id;
            }
        } else if let Some(query_start_time) = requested_start_time {
            let query_end_time = requested_end_time.unwrap_or_else(|| {
                self.clock.get_time_ns().as_i64() / NANOSECONDS_IN_MILLISECOND as i64
            });

            anyhow::ensure!(
                query_start_time <= query_end_time,
                "fill report start time must not exceed end time"
            );
            let mut window_start = query_start_time;
            loop {
                let window_end = window_start
                    .saturating_add(ACCOUNT_TRADES_MAX_INTERVAL_MS)
                    .min(query_end_time);
                let mut from_id = None;
                loop {
                    let start = if from_id.is_none() {
                        Some(
                            Timestamp::from_millisecond(window_start)
                                .context("invalid Binance Spot account-trades start time")?,
                        )
                    } else {
                        None
                    };

                    let end = if from_id.is_none() {
                        Some(
                            Timestamp::from_millisecond(window_end)
                                .context("invalid Binance Spot account-trades end time")?,
                        )
                    } else {
                        None
                    };

                    let page = self
                        .http_client
                        .request_fill_reports_with_cursor(
                            self.account_id,
                            instrument_id,
                            None,
                            start,
                            end,
                            from_id,
                            Some(ACCOUNT_TRADES_PAGE_LIMIT),
                        )
                        .await?;

                    if page.is_empty() {
                        break;
                    }

                    let page_len = page.len();
                    let max_trade_id = max_trade_id(&page)?;
                    let passed_window_end = page
                        .iter()
                        .any(|report| report_time_ms(report) > window_end);

                    reports.extend(page.into_iter().filter(|report| {
                        let report_time = report_time_ms(report);
                        report_time >= window_start
                            && report_time <= window_end
                            && seen_trade_ids.insert(report.trade_id)
                    }));

                    if page_len < ACCOUNT_TRADES_PAGE_LIMIT as usize || passed_window_end {
                        break;
                    }

                    let next_from_id = max_trade_id
                        .checked_add(1)
                        .context("Binance Spot trade ID overflow during pagination")?;
                    anyhow::ensure!(
                        from_id.is_none_or(|cursor| next_from_id > cursor),
                        "Binance Spot account-trades pagination made no progress"
                    );
                    from_id = Some(next_from_id);
                }

                if window_end >= query_end_time {
                    break;
                }

                window_start = window_end.saturating_add(1);
            }
        } else {
            let mut from_id = 0;

            loop {
                let page = self
                    .http_client
                    .request_fill_reports_with_cursor(
                        self.account_id,
                        instrument_id,
                        None,
                        None,
                        None,
                        Some(from_id),
                        Some(ACCOUNT_TRADES_PAGE_LIMIT),
                    )
                    .await?;

                if page.is_empty() {
                    break;
                }

                let page_len = page.len();
                let max_trade_id = max_trade_id(&page)?;

                let passed_end = requested_end_time.is_some_and(|end_time| {
                    page.iter().any(|report| report_time_ms(report) > end_time)
                });

                reports.extend(page.into_iter().filter(|report| {
                    requested_end_time.is_none_or(|end_time| report_time_ms(report) <= end_time)
                        && seen_trade_ids.insert(report.trade_id)
                }));

                if page_len < ACCOUNT_TRADES_PAGE_LIMIT as usize || passed_end {
                    break;
                }

                let next_from_id = max_trade_id
                    .checked_add(1)
                    .context("Binance Spot trade ID overflow during pagination")?;
                anyhow::ensure!(
                    next_from_id > from_id,
                    "Binance Spot account-trades pagination made no progress"
                );
                from_id = next_from_id;
            }
        }

        let mut reports_with_trade_ids = reports
            .into_iter()
            .map(|report| parse_trade_id(&report).map(|trade_id| (report, trade_id)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        reports_with_trade_ids
            .sort_unstable_by_key(|(report, trade_id)| (report.ts_event, *trade_id));
        crate::common::execution::log_report_receipt(
            reports_with_trade_ids.len(),
            "FillReport",
            cmd.log_receipt_level,
        );
        Ok(reports_with_trade_ids
            .into_iter()
            .map(|(report, _)| report)
            .collect())
    }
}

fn validate_order(order: &impl Order, use_gtd: bool) -> Result<(), OrderDeniedReason> {
    if order.is_reduce_only() {
        return Err(OrderDeniedReason::UnsupportedReduceOnly);
    }

    let order_type = order.order_type();
    if !BINANCE_SPOT_SUPPORTED_ORDER_TYPES.contains(&order_type) {
        return Err(OrderDeniedReason::UnsupportedOrderType { order_type });
    }

    let venue_type = order_type_to_binance_spot(order_type, order.is_post_only())
        .map_err(|_| OrderDeniedReason::UnsupportedOrderType { order_type })?;

    if matches!(
        venue_type,
        BinanceSpotOrderType::Limit
            | BinanceSpotOrderType::StopLossLimit
            | BinanceSpotOrderType::TakeProfitLimit
    ) {
        time_in_force_to_binance_spot(order.time_in_force(), use_gtd)
            .map_err(|_| OrderDeniedReason::UnsupportedTimeInForce(order.time_in_force()))?;
    }

    if matches!(
        order_type,
        OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched
    ) && order.trigger_price().is_none()
    {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: "Conditional orders require a trigger price".to_string(),
        });
    }

    if order.is_quote_quantity() && order_type != OrderType::Market {
        return Err(OrderDeniedReason::unsupported_quote_quantity());
    }

    Ok(())
}

fn max_trade_id(reports: &[FillReport]) -> anyhow::Result<i64> {
    let mut max_trade_id = None;

    for report in reports {
        let trade_id = parse_trade_id(report)?;
        max_trade_id = Some(max_trade_id.map_or(trade_id, |current: i64| current.max(trade_id)));
    }

    max_trade_id.context("Binance Spot account-trades page was empty")
}

fn parse_trade_id(report: &FillReport) -> anyhow::Result<i64> {
    report
        .trade_id
        .to_string()
        .parse::<i64>()
        .with_context(|| format!("invalid Binance Spot trade ID {}", report.trade_id))
}

fn report_time_ms(report: &FillReport) -> i64 {
    report.ts_event.as_i64() / NANOSECONDS_IN_MILLISECOND as i64
}

fn normalize_spot_order_status_report(
    report: &mut OrderStatusReport,
    treat_expired_as_canceled: bool,
) {
    if treat_expired_as_canceled && report.order_status == OrderStatus::Expired {
        report.order_status = OrderStatus::Canceled;
    }
}

fn normalize_spot_order_status_reports(
    reports: &mut [OrderStatusReport],
    treat_expired_as_canceled: bool,
) {
    for report in reports {
        normalize_spot_order_status_report(report, treat_expired_as_canceled);
    }
}

async fn wait_for_ws_setup_response(
    timeout: Duration,
    success: impl Future<Output = ()>,
    setup_errors: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    timeout_message: &'static str,
) -> anyhow::Result<()> {
    tokio::pin!(success);

    let result = tokio::time::timeout(timeout, async {
        tokio::select! {
            () = &mut success => Ok(()),
            err = setup_errors.recv() => {
                anyhow::bail!(
                    "{}",
                    err.unwrap_or_else(|| "WS setup error channel closed".to_string()),
                )
            }
        }
    })
    .await;

    result.map_err(|_| anyhow::anyhow!(timeout_message))?
}

#[expect(clippy::too_many_arguments)]
fn dispatch_ws_trading_message(
    msg: BinanceSpotWsTradingMessage,
    emitter: &ExecutionEventEmitter,
    http_client: &BinanceSpotHttpClient,
    account_id: AccountId,
    treat_expired_as_canceled: bool,
    clock: &'static AtomicTime,
    dispatch_state: &WsDispatchState,
    ws_authenticated: &tokio::sync::Notify,
    ws_user_data_subscribed: &tokio::sync::Notify,
    ws_setup_error_tx: &tokio::sync::mpsc::UnboundedSender<String>,
    seen_trade_ids: &std::sync::Arc<Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>>,
    task_spawner: &TaskSpawner,
) {
    match msg {
        BinanceSpotWsTradingMessage::OrderAccepted {
            request_id,
            response,
        } => {
            dispatch_state.pending_requests.remove(&request_id);
            log::debug!(
                "WS order accepted: request_id={request_id}, order_id={}",
                response.order_id
            );
            // OrderAccepted event is synthesized from UDS executionReport (New)
        }
        BinanceSpotWsTradingMessage::OrderRejected {
            request_id,
            status,
            code,
            msg,
        } => {
            log::debug!(
                "WS order rejected: request_id={request_id}, status={status}, code={code}, msg={msg}"
            );

            if let Some((_, pending)) = dispatch_state.pending_requests.remove(&request_id) {
                let code_i64 = i64::from(code);
                let reason = format!("code={code}: {msg}");
                match classify_spot_submit_failure(code_i64, Some(status), &reason) {
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "Ambiguous WS submit failure for {}, awaiting reconciliation: {reason}",
                            pending.client_order_id,
                        );

                        return;
                    }
                    CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {}
                }

                // Clone to drop the DashMap read guard before cleanup_terminal
                let identity = dispatch_state
                    .order_identities
                    .get(&pending.client_order_id)
                    .map(|r| r.clone());

                if let Some(identity) = identity {
                    let due_post_only = code_i64 == BINANCE_GTX_ORDER_REJECT_CODE
                        || (code_i64 == BINANCE_NEW_ORDER_REJECTED_CODE
                            && msg == BINANCE_SPOT_POST_ONLY_REJECT_MSG);
                    let ts_now = clock.get_time_ns();
                    let rejected = OrderRejected::new(
                        emitter.trader_id(),
                        identity.strategy_id,
                        identity.instrument_id,
                        pending.client_order_id,
                        account_id,
                        Ustr::from(&sanitize_reason(&reason)),
                        UUID4::new(),
                        ts_now,
                        ts_now,
                        false,
                        due_post_only,
                    );
                    dispatch_state.cleanup_terminal(pending.client_order_id);
                    emitter.send_order_event(OrderEventAny::Rejected(rejected));
                } else {
                    log::warn!(
                        "No order identity for {}, cannot emit OrderRejected",
                        pending.client_order_id
                    );
                }
            } else {
                log::warn!("No pending request for {request_id}, cannot emit OrderRejected");
            }
        }
        BinanceSpotWsTradingMessage::OrderCanceled {
            request_id,
            response,
        } => {
            dispatch_state.pending_requests.remove(&request_id);
            log::debug!(
                "WS order canceled: request_id={request_id}, order_id={}",
                response.order_id
            );
            // OrderCanceled event is synthesized from UDS executionReport (Canceled)
        }
        BinanceSpotWsTradingMessage::CancelRejected {
            request_id,
            status,
            code,
            msg,
        } => {
            log::debug!(
                "WS cancel rejected: request_id={request_id}, status={status}, code={code}, msg={msg}"
            );

            if let Some((_, pending)) = dispatch_state.pending_requests.remove(&request_id) {
                let reason = format!("code={code}: {msg}");

                match classify_venue_failure(Some(i64::from(code)), Some(status), &reason) {
                    CommandFailure::Ambiguous(_) => {
                        log::warn!(
                            "Ambiguous WS cancel failure for {}, awaiting reconciliation: {reason}",
                            pending.client_order_id,
                        );
                        return;
                    }
                    CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {}
                }

                if let Some(identity) = dispatch_state
                    .order_identities
                    .get(&pending.client_order_id)
                {
                    let ts_now = clock.get_time_ns();

                    let mut rejected = OrderCancelRejected::new(
                        emitter.trader_id(),
                        identity.strategy_id,
                        identity.instrument_id,
                        pending.client_order_id,
                        Ustr::from(&sanitize_reason(&reason)),
                        UUID4::new(),
                        ts_now,
                        ts_now,
                        false,
                        pending.venue_order_id,
                        Some(account_id),
                    );
                    rejected.causation_id = pending.command_id;
                    emitter.send_order_event(OrderEventAny::CancelRejected(rejected));
                }
            }
        }
        BinanceSpotWsTradingMessage::CancelReplaceAccepted {
            request_id,
            new_order_response,
            ..
        } => {
            dispatch_state.pending_requests.remove(&request_id);
            dispatch_state
                .cancel_replace_request_ids
                .remove(&request_id);
            log::debug!(
                "WS cancel-replace accepted: request_id={request_id}, new_id={}",
                new_order_response.order_id,
            );
        }
        BinanceSpotWsTradingMessage::CancelReplaceListAccepted {
            request_id,
            cancel_response,
            new_order_response,
        } => {
            let untracked = dispatch_cancel_replace_accepted(
                &request_id,
                new_order_response.order_id,
                &new_order_response.client_order_id,
                cancel_response,
                emitter,
                dispatch_state,
                clock.get_time_ns(),
            );
            spawn_cancel_list_reconciliation(untracked, http_client, emitter, task_spawner);
        }
        BinanceSpotWsTradingMessage::CancelReplaceRejected {
            request_id,
            status,
            code,
            msg,
        } => {
            log::debug!(
                "WS cancel-replace rejected: request_id={request_id}, status={status}, code={code}, msg={msg}"
            );

            let reason = format!("code={code}: {msg}");
            let is_ambiguous = matches!(
                classify_venue_failure(Some(i64::from(code)), Some(status), &reason),
                CommandFailure::Ambiguous(_)
            );
            let confirmed_cancel = dispatch_state
                .cancel_replace_request_ids
                .remove(&request_id)
                .filter(|_| !is_ambiguous)
                .and_then(|(_, cancel_id)| dispatch_state.on_cancel_replace_rejected(&cancel_id));
            let pending = dispatch_state
                .pending_requests
                .remove(&request_id)
                .map(|(_, pending)| pending);

            if is_ambiguous {
                log::warn!("Ambiguous WS modify failure, awaiting reconciliation: {reason}");
                return;
            }

            if let Some(pending) = &pending {
                if let Some(canceled) = dispatch_state.reject_replace(pending.client_order_id) {
                    dispatch_state.cleanup_terminal(pending.client_order_id);
                    emitter.send_order_event(OrderEventAny::Canceled(canceled));
                    return;
                }

                if let Some(identity) = dispatch_state
                    .order_identities
                    .get(&pending.client_order_id)
                {
                    let ts_now = clock.get_time_ns();

                    let mut rejected = OrderModifyRejected::new(
                        emitter.trader_id(),
                        identity.strategy_id,
                        identity.instrument_id,
                        pending.client_order_id,
                        Ustr::from(&sanitize_reason(&reason)),
                        UUID4::new(),
                        ts_now,
                        ts_now,
                        false,
                        pending.venue_order_id,
                        Some(account_id),
                    );
                    rejected.causation_id = pending.command_id;
                    emitter.send_order_event(OrderEventAny::ModifyRejected(rejected));
                }
            }

            if let Some(report) = confirmed_cancel {
                emit_canceled_after_rejected_replace(
                    emitter,
                    dispatch_state,
                    account_id,
                    report,
                    clock.get_time_ns(),
                );
            }
        }
        BinanceSpotWsTradingMessage::RequestFailed { request_id, msg } => {
            dispatch_state.pending_requests.remove(&request_id);
            dispatch_state
                .cancel_replace_request_ids
                .remove(&request_id);
            log::warn!(
                "WS trading request failed without structured venue response: request_id={request_id}, {msg}"
            );
        }
        BinanceSpotWsTradingMessage::AllOrdersCanceled {
            request_id,
            responses,
        } => {
            dispatch_state.pending_requests.remove(&request_id);
            log::debug!(
                "WS all orders canceled: request_id={request_id}, count={}",
                responses.len()
            );

            match prepare_cancel_all_orders(responses) {
                Ok(canceled_orders) => {
                    let _ = dispatch_order_list_cancels(
                        &canceled_orders,
                        emitter,
                        account_id,
                        dispatch_state,
                        clock.get_time_ns(),
                    );
                }
                Err(e) => log::error!(
                    "Ignoring invalid WS cancel-all response {request_id} to avoid false terminal events: {e}"
                ),
            }
        }
        BinanceSpotWsTradingMessage::UserDataSubscribed { subscription_id } => {
            log::debug!("User data stream subscribed: id={subscription_id}");
            ws_user_data_subscribed.notify_one();
        }
        BinanceSpotWsTradingMessage::ExecutionReport(report) => {
            let ts_init = clock.get_time_ns();
            dispatch_execution_report(
                &report,
                emitter,
                http_client,
                account_id,
                treat_expired_as_canceled,
                dispatch_state,
                seen_trade_ids,
                ts_init,
            );
        }
        BinanceSpotWsTradingMessage::ListStatus(status) => {
            dispatch_list_status(
                &status,
                emitter,
                account_id,
                dispatch_state,
                clock.get_time_ns(),
            );
        }
        BinanceSpotWsTradingMessage::AccountPosition(position) => {
            let ts_init = clock.get_time_ns();
            match parse_spot_account_position(&position, account_id, ts_init) {
                Ok(state) => emitter.send_account_state(state),
                Err(e) => log::error!(
                    "Ignoring invalid spot account position to avoid partial account state: {e:#}"
                ),
            }
        }
        BinanceSpotWsTradingMessage::BalanceUpdate(update) => {
            log::debug!(
                "Balance update: asset={}, delta={}",
                update.asset,
                update.delta,
            );
            let http_client = http_client.clone();
            let emitter = emitter.clone();

            if let Err(e) = task_spawner.spawn(async move {
                match http_client.request_account_state(account_id).await {
                    Ok(state) => emitter.send_account_state(state),
                    Err(e) => {
                        log::warn!("Failed to refresh account state after balance update: {e}");
                    }
                }
            }) {
                log::warn!("Skipping Binance Spot balance refresh after shutdown began: {e}");
            }
        }
        BinanceSpotWsTradingMessage::Connected => {
            log::debug!("WS trading API connected");
        }
        BinanceSpotWsTradingMessage::Authenticated => {
            log::debug!("WS trading API authenticated");
            ws_authenticated.notify_one();
        }
        BinanceSpotWsTradingMessage::AuthenticationRejected(reason) => {
            log::error!("WS trading API authentication failed: {reason}");
            let _ = ws_setup_error_tx.send(reason);
        }
        BinanceSpotWsTradingMessage::Reconnected => {
            log::info!("WS trading API reconnected");
        }
        BinanceSpotWsTradingMessage::ServerShutdown { event_time } => {
            log::warn!(
                "WS trading API server shutdown notice (event_time={event_time}); reconnect expected within ~10 minutes"
            );
        }
        BinanceSpotWsTradingMessage::Error(err) => {
            log::error!("WS trading API error: {err}");
            let _ = ws_setup_error_tx.send(err);
        }
        BinanceSpotWsTradingMessage::UserDataSubscriptionRejected(reason) => {
            log::error!("WS trading API user data subscription failed: {reason}");
            let _ = ws_setup_error_tx.send(reason);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PreparedCancelOrder {
    venue_order_id: VenueOrderId,
    transaction_time: i64,
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
    order_list_id: Option<i64>,
}

fn dispatch_cancel_replace_accepted(
    request_id: &str,
    new_order_id: i64,
    new_client_order_id: &str,
    response: BinanceCancelOrderListResponse,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) -> Vec<PreparedCancelOrder> {
    let pending = state.pending_requests.remove(request_id);
    state.cancel_replace_request_ids.remove(request_id);
    log::debug!("WS cancel-replace accepted: request_id={request_id}, new_id={new_order_id}");

    let Some((_, pending)) = pending else {
        return Vec::new();
    };

    let Ok(target) = decode_client_order_id(new_client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
    else {
        log::warn!(
            "Ignoring WS cancel-replace list response {request_id} with an invalid replacement client ID"
        );
        return Vec::new();
    };

    let canceled =
        match prepare_cancel_all_orders([BinanceCancelOpenOrdersResponse::OrderList(response)]) {
            Ok(canceled) => canceled,
            Err(e) => {
                log::warn!("Ignoring invalid WS cancel-replace list response {request_id}: {e}");
                return Vec::new();
            }
        };

    if !canceled.iter().any(|order| {
        order.client_order_id == target
            && pending.client_order_id == target
            && pending
                .venue_order_id
                .is_none_or(|id| order.venue_order_id == id)
    }) {
        log::warn!(
            "Ignoring WS cancel-replace list response {request_id} without the requested order"
        );
        return Vec::new();
    }

    // The user stream supplies the replacement update for the requested leg.
    dispatch_order_list_cancels(
        canceled
            .iter()
            .filter(|order| order.client_order_id != target),
        emitter,
        emitter.account_id(),
        state,
        ts_init,
    )
}

fn dispatch_http_cancel(
    command: &CancelOrder,
    venue_order_id: VenueOrderId,
    order_list: Option<BinanceCancelOrderListResponse>,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    lifecycle_lock: &Mutex<()>,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<PreparedCancelOrder>> {
    let _guard = order_list.as_ref().map(|_| lifecycle_lock.lock());
    let client_order_id = command.client_order_id;
    let account_id = emitter.account_id();

    let untracked = if let Some(response) = order_list {
        let canceled_orders =
            prepare_cancel_all_orders([BinanceCancelOpenOrdersResponse::OrderList(response)])?;
        anyhow::ensure!(
            canceled_orders.iter().any(|order| {
                order.client_order_id == client_order_id
                    && order.venue_order_id == venue_order_id
                    && order.instrument_id == command.instrument_id
            }),
            "Spot order-list cancellation did not match the requested order {client_order_id}",
        );

        let untracked =
            dispatch_order_list_cancels(&canceled_orders, emitter, account_id, state, ts_init);
        let untracked = untracked
            .into_iter()
            .filter(|order| order.venue_order_id != venue_order_id)
            .collect();

        if state.is_terminal(&client_order_id)
            || state.order_identities.contains_key(&client_order_id)
        {
            return Ok(untracked);
        }

        state.mark_terminal(client_order_id);
        untracked
    } else {
        Vec::new()
    };

    state.cleanup_terminal(client_order_id);

    let canceled = OrderCanceled::new(
        emitter.trader_id(),
        command.strategy_id,
        command.instrument_id,
        client_order_id,
        UUID4::new(),
        ts_init,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
    );

    emitter.send_order_event(OrderEventAny::Canceled(canceled));
    Ok(untracked)
}

fn prepare_cancel_all_orders(
    responses: impl IntoIterator<Item = BinanceCancelOpenOrdersResponse>,
) -> anyhow::Result<Vec<PreparedCancelOrder>> {
    let mut prepared = Vec::new();
    let mut order_ids = AHashSet::new();
    let mut client_order_ids = AHashSet::new();

    for response in responses {
        match response {
            BinanceCancelOpenOrdersResponse::Order(response) => prepare_cancel_order(
                &response,
                None,
                &mut order_ids,
                &mut client_order_ids,
                &mut prepared,
            )?,
            BinanceCancelOpenOrdersResponse::OrderList(response) => {
                prepare_cancel_order_list(
                    response,
                    &mut order_ids,
                    &mut client_order_ids,
                    &mut prepared,
                )?;
            }
        }
    }

    Ok(prepared)
}

fn prepare_cancel_order_list(
    response: BinanceCancelOrderListResponse,
    order_ids: &mut AHashSet<(InstrumentId, i64)>,
    client_order_ids: &mut AHashSet<ClientOrderId>,
    prepared: &mut Vec<PreparedCancelOrder>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        response.order_list_id >= 0 && !response.symbol.is_empty(),
        "order list has an invalid list ID or empty symbol",
    );
    anyhow::ensure!(
        response.list_status_type == SbeListStatusType::AllDone
            && response.list_order_status == SbeListOrderStatus::AllDone,
        "order list {} was not fully canceled: status={:?}, order_status={:?}",
        response.order_list_id,
        response.list_status_type,
        response.list_order_status,
    );
    anyhow::ensure!(
        !response.orders.is_empty() && response.orders.len() == response.order_reports.len(),
        "order list {} has {} orders and {} reports",
        response.order_list_id,
        response.orders.len(),
        response.order_reports.len(),
    );

    let mut list_orders = AHashMap::with_capacity(response.orders.len());
    for order in response.orders {
        anyhow::ensure!(
            order.symbol == response.symbol,
            "order list {} contains order {} for symbol {}, expected {}",
            response.order_list_id,
            order.order_id,
            order.symbol,
            response.symbol,
        );
        anyhow::ensure!(
            list_orders.insert(order.order_id, order).is_none(),
            "order list {} contains a duplicate order ID",
            response.order_list_id,
        );
    }

    for report in response.order_reports {
        anyhow::ensure!(
            report.order_list_id == Some(response.order_list_id),
            "order {} reports order-list ID {:?}, expected {}",
            report.order_id,
            report.order_list_id,
            response.order_list_id,
        );
        let order = list_orders.remove(&report.order_id).with_context(|| {
            format!(
                "order-list report {} is absent from list {}",
                report.order_id, response.order_list_id
            )
        })?;
        anyhow::ensure!(
            report.symbol == response.symbol
                && report.symbol == order.symbol
                && report.orig_client_order_id == order.client_order_id,
            "order-list report {} does not match its order identity",
            report.order_id,
        );
        prepare_cancel_order(
            &report,
            Some(response.order_list_id),
            order_ids,
            client_order_ids,
            prepared,
        )?;
    }

    anyhow::ensure!(
        list_orders.is_empty(),
        "order list {} is missing {} child reports",
        response.order_list_id,
        list_orders.len(),
    );
    Ok(())
}

fn prepare_cancel_order(
    response: &BinanceCancelOrderResponse,
    order_list_id: Option<i64>,
    order_ids: &mut AHashSet<(InstrumentId, i64)>,
    client_order_ids: &mut AHashSet<ClientOrderId>,
    prepared: &mut Vec<PreparedCancelOrder>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        response.order_id >= 0
            && !response.symbol.is_empty()
            && !response.orig_client_order_id.is_empty(),
        "cancel-all response has an invalid order ID, symbol, or original client order ID",
    );
    anyhow::ensure!(
        response.status == SbeOrderStatus::Canceled,
        "order {} reports status {:?}, expected Canceled",
        response.order_id,
        response.status,
    );
    let client_order_id = decode_client_order_id(
        &response.orig_client_order_id,
        BINANCE_NAUTILUS_SPOT_BROKER_ID,
    )?;
    let instrument_id = InstrumentId::new(response.symbol.as_str().into(), *BINANCE_VENUE);
    anyhow::ensure!(
        order_ids.insert((instrument_id, response.order_id)),
        "cancel-all response contains duplicate order ID {} for {}",
        response.order_id,
        instrument_id,
    );
    anyhow::ensure!(
        client_order_ids.insert(client_order_id),
        "cancel-all response contains duplicate client order ID {client_order_id}",
    );
    prepared.push(PreparedCancelOrder {
        venue_order_id: VenueOrderId::new(response.order_id.to_string()),
        transaction_time: response.transact_time,
        client_order_id,
        instrument_id,
        order_list_id,
    });
    Ok(())
}

fn dispatch_list_status(
    status: &BinanceSpotListStatus,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    let Ok(ts_event) = parse_micros(status.transaction_time_us, "list transaction time") else {
        return;
    };

    let executing = status.list_status_type == SbeListStatusType::ExecStarted
        && status.list_order_status == SbeListOrderStatus::Executing;
    let rejected = status.list_status_type == SbeListStatusType::Response
        && status.list_order_status == SbeListOrderStatus::Reject
        && !status.reject_reason.trim().is_empty()
        && status.reject_reason != "NONE";

    if !executing && !rejected {
        return;
    }

    for child in &status.orders {
        let Ok(client_order_id) =
            decode_client_order_id(&child.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
        else {
            continue;
        };

        let identity = state
            .order_identities
            .get(&client_order_id)
            .map(|entry| entry.clone());

        let Some(identity) = identity else {
            continue;
        };

        if identity.instrument_id.symbol.as_str() != child.symbol.as_str() {
            log::warn!(
                "Ignoring list {} child {client_order_id} with mismatched instrument",
                status.order_list_id
            );
            continue;
        }

        if rejected {
            reject_spot_list_child(
                emitter,
                state,
                account_id,
                client_order_id,
                &status.reject_reason,
                ts_event,
                ts_init,
            );
            continue;
        }

        let venue_order_id = VenueOrderId::new(child.order_id.to_string());
        if let Some(list) = state.order_lists.get(&client_order_id) {
            if list.order_list_id != status.order_list_id || list.venue_order_id != venue_order_id {
                log::warn!("Ignoring conflicting list identity for {client_order_id}");
            }

            continue;
        }

        let execution_report_seen =
            state.has_emitted_accepted(&client_order_id) || state.has_filled(&client_order_id);
        if !state.has_emitted_accepted(&client_order_id) {
            state.insert_accepted(client_order_id);

            let accepted = OrderAccepted::new(
                emitter.trader_id(),
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
            );
            emitter.send_order_event(OrderEventAny::Accepted(accepted));
        }

        state.order_lists.insert(
            client_order_id,
            OrderListIdentity {
                order_list_id: status.order_list_id,
                venue_order_id,
                execution_report_seen,
            },
        );
    }
}

fn reject_spot_list_child(
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    client_order_id: ClientOrderId,
    reason: &str,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    if state.has_emitted_accepted(&client_order_id) || state.has_filled(&client_order_id) {
        return;
    }

    let Some((_, identity)) = state.order_identities.remove(&client_order_id) else {
        return;
    };

    state
        .pending_requests
        .retain(|_, request| request.client_order_id != client_order_id);
    state.mark_terminal(client_order_id);
    state.cleanup_terminal(client_order_id);

    let rejected = OrderRejected::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        account_id,
        Ustr::from(reason),
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        false,
    );
    emitter.send_order_event(OrderEventAny::Rejected(rejected));
}

fn dispatch_order_list_cancels<'a>(
    orders: impl IntoIterator<Item = &'a PreparedCancelOrder>,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) -> Vec<PreparedCancelOrder> {
    let mut untracked = Vec::new();

    for order in orders
        .into_iter()
        .filter(|order| order.order_list_id.is_some())
    {
        if state.is_terminal(&order.client_order_id) {
            continue;
        }

        if state.order_identities.contains_key(&order.client_order_id) {
            dispatch_order_list_canceled(order, emitter, account_id, state, ts_init);
        } else {
            untracked.push(*order);
        }
    }

    untracked
}

fn spawn_cancel_list_reconciliation(
    orders: Vec<PreparedCancelOrder>,
    http_client: &BinanceSpotHttpClient,
    emitter: &ExecutionEventEmitter,
    task_spawner: &TaskSpawner,
) {
    if orders.is_empty() {
        return;
    }

    let http_client = http_client.clone();
    let emitter = emitter.clone();

    if let Err(e) = task_spawner.spawn(async move {
        reconcile_canceled_list_orders(orders, &http_client, &emitter).await;
    }) {
        log::warn!("Skipping Spot list cancellation reconciliation during shutdown: {e}");
    }
}

async fn reconcile_canceled_list_orders(
    orders: Vec<PreparedCancelOrder>,
    http_client: &BinanceSpotHttpClient,
    emitter: &ExecutionEventEmitter,
) {
    for order in orders {
        let result = http_client
            .request_order_status_report_with_list_id(
                emitter.account_id(),
                order.instrument_id,
                Some(order.venue_order_id),
                None,
            )
            .await;

        match result {
            Ok(Some((mut report, order_list_id)))
                if order_list_id == order.order_list_id
                    && report.venue_order_id == order.venue_order_id
                    && report.order_status == OrderStatus::Canceled =>
            {
                // Binance can replace the client ID on cancel. The list reply has the original ID.
                report.client_order_id = Some(order.client_order_id);
                emitter.send_order_status_report(report);
            }
            Ok(_) => log::warn!(
                "Could not confirm the Spot list cancellation for {} through reconciliation",
                order.client_order_id,
            ),
            Err(e) => log::warn!(
                "Failed to reconcile Spot list cancellation for {}: {e}",
                order.client_order_id,
            ),
        }
    }
}

fn dispatch_order_list_canceled(
    canceled_order: &PreparedCancelOrder,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    state: &WsDispatchState,
    ts_init: UnixNanos,
) {
    let client_order_id = canceled_order.client_order_id;

    if state
        .current_venue_order_id(&client_order_id)
        .is_some_and(|venue_order_id| canceled_order.venue_order_id != venue_order_id)
        || state
            .order_lists
            .get(&client_order_id)
            .is_some_and(|identity| {
                canceled_order.order_list_id != Some(identity.order_list_id)
                    || canceled_order.venue_order_id != identity.venue_order_id
            })
    {
        log::warn!("Ignoring cancellation with conflicting list identity for {client_order_id}");
        return;
    }

    let identity = state
        .order_identities
        .remove_if(&client_order_id, |_, identity| {
            identity.instrument_id == canceled_order.instrument_id
        });

    let Some((_, identity)) = identity else {
        if state.order_identities.contains_key(&client_order_id) {
            log::error!(
                "Ignoring cancel-all result for {client_order_id}: tracked instrument does not match {}",
                canceled_order.instrument_id,
            );
        } else {
            state
                .pending_requests
                .retain(|_, pending| pending.client_order_id != client_order_id);
            log::debug!("Skipping duplicate cancel-all result for {client_order_id}");
        }
        return;
    };

    state
        .pending_requests
        .retain(|_, pending| pending.client_order_id != client_order_id);
    let ts_event = parse_micros_or_init(
        canceled_order.transaction_time,
        "Spot cancel-all transaction time",
        ts_init,
    );
    ensure_accepted_emitted(
        client_order_id,
        account_id,
        canceled_order.venue_order_id,
        &identity,
        emitter,
        state,
        ts_event,
    );
    state.mark_terminal(client_order_id);
    state.cleanup_terminal(client_order_id);
    let canceled = OrderCanceled::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        Some(canceled_order.venue_order_id),
        Some(account_id),
        None,
    );
    emitter.send_order_event(OrderEventAny::Canceled(canceled));
}

fn build_new_order_params(
    order: &impl Order,
    client_order_id: ClientOrderId,
    is_post_only: bool,
    is_quote_quantity: bool,
    use_gtd: bool,
) -> anyhow::Result<NewOrderParams> {
    let binance_side = BinanceSide::try_from(order.order_side())?;
    let binance_order_type = order_type_to_binance_spot(order.order_type(), is_post_only)?;

    let requires_trigger = matches!(
        order.order_type(),
        OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched
    );

    if requires_trigger && order.trigger_price().is_none() {
        anyhow::bail!("Conditional orders require a trigger price");
    }

    let supports_tif = matches!(
        binance_order_type,
        BinanceSpotOrderType::Limit
            | BinanceSpotOrderType::StopLossLimit
            | BinanceSpotOrderType::TakeProfitLimit
    );
    let binance_tif = if supports_tif {
        Some(time_in_force_to_binance_spot(
            order.time_in_force(),
            use_gtd,
        )?)
    } else {
        None
    };

    let qty_str = order.quantity().to_string();
    let (base_qty, quote_qty) = if is_quote_quantity {
        (None, Some(qty_str))
    } else {
        (Some(qty_str), None)
    };

    let client_id_str = encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);

    Ok(NewOrderParams {
        symbol: order.instrument_id().symbol.to_string(),
        side: binance_side,
        order_type: binance_order_type,
        time_in_force: binance_tif,
        quantity: base_qty,
        quote_order_qty: quote_qty,
        price: order.price().map(|p| p.to_string()),
        new_client_order_id: Some(client_id_str),
        stop_price: order.trigger_price().map(|p| p.to_string()),
        trailing_delta: None,
        iceberg_qty: order.display_qty().map(|q| q.to_string()),
        new_order_resp_type: Some(BinanceOrderResponseType::Full),
        self_trade_prevention_mode: None,
        strategy_id: None,
        strategy_type: None,
    })
}

fn build_spot_order_list_params(
    order_list_id: &str,
    orders: &[OrderAny],
    use_gtd: bool,
) -> Result<NewOcoOrderListParams, String> {
    let has_grouped_order = orders.iter().any(is_grouped_order);

    if has_grouped_order {
        return build_spot_oco_order_list_params(order_list_id, orders, use_gtd);
    }

    Err("Binance Spot order-list submission currently supports only OCO lists".to_string())
}

fn build_spot_oco_order_list_params(
    order_list_id: &str,
    orders: &[OrderAny],
    use_gtd: bool,
) -> Result<NewOcoOrderListParams, String> {
    if orders.len() != 2 {
        return Err(format!(
            "Binance Spot OCO order-list submission requires exactly 2 orders, was {}",
            orders.len()
        ));
    }

    if orders
        .iter()
        .any(|order| order.contingency_type() != Some(ContingencyType::Oco))
    {
        return Err(
            "Binance Spot grouped order-list submission currently supports only OCO lists"
                .to_string(),
        );
    }

    let first = &orders[0];
    let second = &orders[1];
    if first.instrument_id() != second.instrument_id() {
        return Err("Binance Spot OCO order-list legs must use the same instrument".to_string());
    }

    if first.order_side() != second.order_side() {
        return Err("Binance Spot OCO order-list legs must use the same side".to_string());
    }

    if first.quantity() != second.quantity() {
        return Err("Binance Spot OCO order-list legs must use the same quantity".to_string());
    }

    if first.is_quote_quantity() || second.is_quote_quantity() {
        return Err(OrderDeniedReason::unsupported_quote_quantity().to_string());
    }

    let mut above = None;
    let mut below = None;

    for order in orders {
        let params = build_new_order_params(
            order,
            order.client_order_id(),
            order.is_post_only(),
            false,
            use_gtd,
        )
        .map_err(|e| e.to_string())?;

        match spot_oco_leg_position(params.side, params.order_type)? {
            SpotOcoLegPosition::Above => {
                if above.replace(params).is_some() {
                    return Err(
                        "Binance Spot OCO order-list resolved more than one above leg".to_string(),
                    );
                }
            }
            SpotOcoLegPosition::Below => {
                if below.replace(params).is_some() {
                    return Err(
                        "Binance Spot OCO order-list resolved more than one below leg".to_string(),
                    );
                }
            }
        }
    }

    let above = above.ok_or_else(|| "Binance Spot OCO order-list missing above leg".to_string())?;
    let below = below.ok_or_else(|| "Binance Spot OCO order-list missing below leg".to_string())?;
    let quantity = above
        .quantity
        .clone()
        .ok_or_else(|| "Binance Spot OCO order-list requires base quantity".to_string())?;

    Ok(NewOcoOrderListParams {
        symbol: first.instrument_id().symbol.to_string(),
        list_client_order_id: Some(order_list_id.to_string()),
        side: above.side,
        quantity,
        above_type: above.order_type,
        above_client_order_id: above.new_client_order_id,
        above_iceberg_qty: above.iceberg_qty,
        above_price: above.price,
        above_stop_price: above.stop_price,
        above_time_in_force: above.time_in_force,
        below_type: below.order_type,
        below_client_order_id: below.new_client_order_id,
        below_iceberg_qty: below.iceberg_qty,
        below_price: below.price,
        below_stop_price: below.stop_price,
        below_time_in_force: below.time_in_force,
        new_order_resp_type: Some(BinanceOrderResponseType::Full),
        self_trade_prevention_mode: None,
    })
}

enum SpotOcoLegPosition {
    Above,
    Below,
}

fn spot_oco_leg_position(
    side: BinanceSide,
    order_type: BinanceSpotOrderType,
) -> Result<SpotOcoLegPosition, String> {
    match (side, order_type) {
        (
            BinanceSide::Sell,
            BinanceSpotOrderType::LimitMaker
            | BinanceSpotOrderType::TakeProfit
            | BinanceSpotOrderType::TakeProfitLimit,
        )
        | (
            BinanceSide::Buy,
            BinanceSpotOrderType::StopLoss | BinanceSpotOrderType::StopLossLimit,
        ) => Ok(SpotOcoLegPosition::Above),
        (
            BinanceSide::Sell,
            BinanceSpotOrderType::StopLoss | BinanceSpotOrderType::StopLossLimit,
        )
        | (
            BinanceSide::Buy,
            BinanceSpotOrderType::LimitMaker
            | BinanceSpotOrderType::TakeProfit
            | BinanceSpotOrderType::TakeProfitLimit,
        ) => Ok(SpotOcoLegPosition::Below),
        (_, unsupported) => Err(format!(
            "Unsupported Binance Spot OCO leg order type: {unsupported:?}"
        )),
    }
}

fn is_grouped_order(order: &OrderAny) -> bool {
    order.contingency_type().is_some()
        || order
            .linked_order_ids()
            .is_some_and(|linked_order_ids| !linked_order_ids.is_empty())
}

fn classify_spot_http_submit_failure(error: &BinanceSpotHttpError) -> CommandFailure {
    match error {
        BinanceSpotHttpError::BinanceError { code, status, .. } => {
            classify_spot_submit_failure(*code, Some(*status), &error.to_string())
        }
        _ => classify_spot_http_failure(error),
    }
}

fn classify_spot_submit_failure(code: i64, status: Option<u16>, reason: &str) -> CommandFailure {
    // Spot -1015 confirms rejection, but ambiguous HTTP statuses other than 429 take precedence
    if code == BINANCE_ORDER_RATE_LIMIT_CODE
        && !status.is_some_and(|status| {
            status != BINANCE_RATE_LIMIT_STATUS && is_retryable_http_status(status)
        })
    {
        CommandFailure::venue_rejected(reason)
    } else {
        classify_venue_failure(Some(code), status, reason)
    }
}

fn handle_spot_order_submit_success(client_order_id: ClientOrderId, venue_order_id: VenueOrderId) {
    log::debug!(
        "Order submit succeeded: client_order_id={client_order_id}, venue_order_id={venue_order_id}",
    );
}

async fn submit_spot_order_list(
    http_client: &BinanceSpotHttpClient,
    params: &NewOcoOrderListParams,
) -> Result<(), BinanceSpotHttpError> {
    let response = http_client.submit_oco_order_list(params).await?;
    log::debug!(
        "Order list submit succeeded: order_list_id={}, order_count={}",
        response.order_list_id,
        response.orders.len(),
    );
    Ok(())
}

fn handle_spot_order_list_submit_error(
    event_emitter: &ExecutionEventEmitter,
    dispatch_state: &WsDispatchState,
    account_id: AccountId,
    clock: &'static AtomicTime,
    orders: &[OrderAny],
    error: BinanceSpotHttpError,
) -> anyhow::Result<()> {
    match classify_spot_http_submit_failure(&error) {
        CommandFailure::Ambiguous(reason) => {
            log::warn!("Ambiguous order-list submit failure, awaiting reconciliation: {reason}");
        }
        CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
            // An order list is validated and placed atomically by the venue, so a
            // request-scoped rejection or a proven unsent request applies to every child
            let ts_now = clock.get_time_ns();
            let reason = format!("submit-order-list-error: {}", sanitize_reason(&reason));

            for order in orders {
                reject_spot_list_child(
                    event_emitter,
                    dispatch_state,
                    account_id,
                    order.client_order_id(),
                    &reason,
                    ts_now,
                    ts_now,
                );
            }
        }
    }

    Err(error.into())
}

fn build_cancel_order_params(cmd: &CancelOrder, prefer_client_order_id: bool) -> CancelOrderParams {
    let order_id = cmd
        .venue_order_id
        .and_then(|id| id.inner().parse::<i64>().ok());

    if let Some(order_id) = order_id
        && !prefer_client_order_id
    {
        CancelOrderParams::by_order_id(cmd.instrument_id.symbol.to_string(), order_id)
    } else {
        let client_id_str = encode_broker_id(&cmd.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);
        CancelOrderParams::by_client_order_id(cmd.instrument_id.symbol.to_string(), client_id_str)
    }
}

/// Returns a unique `cancelNewClientOrderId` for a cancel-replace request.
///
/// Registered in [`WsDispatchState`] so the cancel half's `CANCELED` report can
/// be matched to the request that produced it.
fn cancel_replace_cancel_id() -> String {
    format!("CR-{}", UUID4::new().as_str().replace('-', ""))
}

/// Emits the confirmed cancellation of a cancel-replace whose replacement the
/// venue rejected: `OrderCanceled` for a tracked order, or the withheld status
/// report for an order without a dispatch identity (recovered after restart or
/// claimed through reconciliation) so reconciliation applies it.
fn emit_canceled_after_rejected_replace(
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    report: OrderStatusReport,
    ts_init: UnixNanos,
) {
    let identity = report
        .client_order_id
        .and_then(|cid| state.order_identities.get(&cid).map(|r| r.clone()));
    if let Some(client_order_id) = report.client_order_id {
        state.cleanup_terminal(client_order_id);
    }
    let (Some(client_order_id), Some(identity)) = (report.client_order_id, identity) else {
        emitter.send_order_status_report(report);
        return;
    };

    let canceled = OrderCanceled::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        UUID4::new(),
        report.ts_last,
        ts_init,
        false,
        Some(report.venue_order_id),
        Some(account_id),
        None,
    );
    emitter.send_order_event(OrderEventAny::Canceled(canceled));
}

// Replay a withheld cancel report only after the modify outcome is definitive
fn handle_http_modify_failure(
    error: &anyhow::Error,
    command: &ModifyOrder,
    cancel_id: &str,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    account_id: AccountId,
    ts_now: UnixNanos,
) {
    let failure = error.downcast_ref::<BinanceSpotHttpError>().map_or_else(
        || CommandFailure::Ambiguous(error.to_string()),
        classify_spot_http_failure,
    );

    match failure {
        CommandFailure::Ambiguous(reason) => {
            log::warn!(
                "Ambiguous modify failure for {}, awaiting reconciliation: {reason}",
                command.client_order_id
            );
        }
        CommandFailure::NotSent(reason) => {
            if let Some(canceled) = state.reject_replace(command.client_order_id) {
                state.cleanup_terminal(command.client_order_id);
                emitter.send_order_event(OrderEventAny::Canceled(canceled));
            }

            let mut rejected_event = OrderModifyDenied::new(
                emitter.trader_id(),
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                format!("modify-order-error: {}", sanitize_reason(&reason)).into(),
                UUID4::new(),
                ts_now,
                ts_now,
                command.venue_order_id,
                Some(account_id),
            );
            rejected_event.causation_id = Some(command.command_id);
            emitter.send_order_event(OrderEventAny::ModifyDenied(rejected_event));
            if let Some(report) = state.on_cancel_replace_rejected(cancel_id) {
                emit_canceled_after_rejected_replace(emitter, state, account_id, report, ts_now);
            }
        }
        CommandFailure::VenueRejected(reason) => {
            if let Some(canceled) = state.reject_replace(command.client_order_id) {
                state.cleanup_terminal(command.client_order_id);
                emitter.send_order_event(OrderEventAny::Canceled(canceled));
                return;
            }

            let mut rejected_event = OrderModifyRejected::new(
                emitter.trader_id(),
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                format!("modify-order-error: {}", sanitize_reason(&reason)).into(),
                UUID4::new(),
                ts_now,
                ts_now,
                false,
                command.venue_order_id,
                Some(account_id),
            );
            rejected_event.causation_id = Some(command.command_id);
            emitter.send_order_event(OrderEventAny::ModifyRejected(rejected_event));

            if let Some(report) = state.on_cancel_replace_rejected(cancel_id) {
                emit_canceled_after_rejected_replace(emitter, state, account_id, report, ts_now);
            }
        }
    }
}

fn build_cancel_replace_params(
    cmd: &ModifyOrder,
    order: &impl Order,
    quantity: Quantity,
    use_gtd: bool,
    cancel_new_client_order_id: String,
) -> anyhow::Result<CancelReplaceOrderParams> {
    let binance_side = BinanceSide::try_from(order.order_side())?;
    let binance_order_type = order_type_to_binance_spot(order.order_type(), false)?;
    let binance_tif = time_in_force_to_binance_spot(order.time_in_force(), use_gtd)?;

    let cancel_order_id: Option<i64> = cmd
        .venue_order_id
        .map(|id| {
            id.inner()
                .parse::<i64>()
                .map_err(|_| anyhow::anyhow!("Invalid venue order ID: {id}"))
        })
        .transpose()?;

    let client_id_str = encode_broker_id(&cmd.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);

    Ok(CancelReplaceOrderParams {
        symbol: cmd.instrument_id.symbol.to_string(),
        side: binance_side,
        order_type: binance_order_type,
        cancel_replace_mode: BinanceCancelReplaceMode::StopOnFailure,
        time_in_force: Some(binance_tif),
        quantity: Some(quantity.to_string()),
        quote_order_qty: None,
        price: cmd.price.map(|p| p.to_string()),
        cancel_order_id,
        cancel_orig_client_order_id: if cancel_order_id.is_none() {
            Some(client_id_str.clone())
        } else {
            None
        },
        cancel_new_client_order_id: Some(cancel_new_client_order_id),
        new_client_order_id: Some(client_id_str),
        stop_price: None,
        trailing_delta: None,
        iceberg_qty: None,
        new_order_resp_type: Some(BinanceOrderResponseType::Full),
        self_trade_prevention_mode: None,
    })
}

/// Dispatches a Spot execution report with tracked/untracked routing.
///
/// Tracked orders (with registered identity) produce proper order events.
/// Untracked orders fall back to execution reports for reconciliation.
#[expect(clippy::too_many_arguments)]
fn dispatch_execution_report(
    report: &BinanceSpotExecutionReport,
    emitter: &ExecutionEventEmitter,
    http_client: &BinanceSpotHttpClient,
    account_id: AccountId,
    treat_expired_as_canceled: bool,
    dispatch_state: &WsDispatchState,
    seen_trade_ids: &std::sync::Arc<Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>>,
    ts_init: UnixNanos,
) {
    let symbol = report.symbol;
    let instrument_id = InstrumentId::new(symbol.into(), *BINANCE_VENUE);
    let Some(instrument) = http_client.get_instrument(&symbol) else {
        log::warn!("Cannot dispatch Spot execution report for uncached instrument {instrument_id}");
        return;
    };
    let (price_precision, size_precision) =
        (instrument.price_precision(), instrument.size_precision());

    if report.execution_type == BinanceSpotExecutionType::Canceled
        && dispatch_state.has_cancel_replace(&report.client_order_id)
    {
        match parse_spot_exec_report_to_order_status(
            report,
            instrument_id,
            price_precision,
            size_precision,
            account_id,
            treat_expired_as_canceled,
            ts_init,
        ) {
            Ok(status) => {
                if dispatch_state.on_cancel_replace_canceled(&report.client_order_id, status) {
                    // Cancel half of a cancel-replace: the replacement `NEW` drives `OrderUpdated`
                    log::debug!(
                        "Withholding cancel-replace cancel report: client_order_id={}, venue_order_id={}",
                        report.order_client_order_id(),
                        report.order_id
                    );
                    return;
                }
            }
            Err(e) => log::warn!(
                "Cannot withhold cancel-replace cancel report, dispatching normally: {e}"
            ),
        }
    }

    let client_order_id = match decode_client_order_id(
        report.order_client_order_id(),
        BINANCE_NAUTILUS_SPOT_BROKER_ID,
    ) {
        Ok(client_order_id) => client_order_id,
        Err(e) => {
            log::warn!("Skipping Spot execution report with invalid client order ID: {e}");
            return;
        }
    };

    let identity = dispatch_state
        .order_identities
        .get(&client_order_id)
        .map(|r| r.clone());

    if let Some(identity) = identity {
        dispatch_tracked_execution_report(
            report,
            emitter,
            account_id,
            treat_expired_as_canceled,
            dispatch_state,
            seen_trade_ids,
            client_order_id,
            &identity,
            instrument_id,
            price_precision,
            size_precision,
            instrument.quote_currency(),
            ts_init,
        );
    } else {
        dispatch_untracked_execution_report(
            report,
            emitter,
            account_id,
            treat_expired_as_canceled,
            dispatch_state,
            client_order_id,
            seen_trade_ids,
            instrument_id,
            price_precision,
            size_precision,
            ts_init,
        );
    }
}

/// Dispatches a tracked execution report as proper order events.
#[expect(clippy::too_many_arguments)]
fn dispatch_tracked_execution_report(
    report: &BinanceSpotExecutionReport,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    treat_expired_as_canceled: bool,
    state: &WsDispatchState,
    seen_trade_ids: &std::sync::Arc<Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>>,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    quote_currency: Currency,
    ts_init: UnixNanos,
) {
    let venue_order_id = VenueOrderId::new(report.order_id.to_string());
    let ts_event = parse_millis_or_init(report.event_time, "Spot execution event time", ts_init);

    match report.execution_type {
        BinanceSpotExecutionType::Unknown => {
            log::warn!("Skipping unknown Spot execution type for {}", report.symbol);
        }
        BinanceSpotExecutionType::New => {
            if state.is_order_new_stale(&client_order_id, venue_order_id) {
                log::debug!("Skipping New for already-filled {client_order_id}");
                return;
            }

            let Some(price) =
                parse_spot_execution_report_price(report, &report.price, price_precision, "price")
            else {
                return;
            };
            let Some(quantity) = parse_spot_execution_report_quantity(
                report,
                &report.original_qty,
                size_precision,
                "original_qty",
            ) else {
                return;
            };
            let Some(stop_price) =
                parse_spot_execution_report_decimal(report, &report.stop_price, "stop_price")
            else {
                return;
            };
            let trigger = if stop_price > Decimal::ZERO {
                let Some(trigger_price) = parse_spot_execution_report_price(
                    report,
                    &report.stop_price,
                    price_precision,
                    "stop_price",
                ) else {
                    return;
                };
                Some(trigger_price)
            } else {
                None
            };

            let Some(changed) = identity.is_quote_quantity.then_some(false).or_else(|| {
                state.record_order_update(client_order_id, venue_order_id, quantity, price, trigger)
            }) else {
                return;
            };

            let first_list_report =
                state
                    .order_lists
                    .get_mut(&client_order_id)
                    .is_some_and(|mut list| {
                        let first =
                            !list.execution_report_seen && list.venue_order_id == venue_order_id;
                        list.execution_report_seen = true;
                        first
                    });

            if state.has_emitted_accepted(&client_order_id) {
                if !changed || first_list_report {
                    return;
                }
                let updated = OrderUpdated::new(
                    emitter.trader_id(),
                    identity.strategy_id,
                    identity.instrument_id,
                    client_order_id,
                    quantity,
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    Some(price),
                    trigger,
                    None,  // protection_price
                    false, // is_quote_quantity
                );
                emitter.send_order_event(OrderEventAny::Updated(updated));
                return;
            }
            state.insert_accepted(client_order_id);
            let accepted = OrderAccepted::new(
                emitter.trader_id(),
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
            );
            emitter.send_order_event(OrderEventAny::Accepted(accepted));
        }
        BinanceSpotExecutionType::Trade => {
            let dedup_key = (report.symbol, report.trade_id);
            let is_duplicate = state.has_trade(&client_order_id, &dedup_key, seen_trade_ids);

            if is_duplicate {
                log::debug!(
                    "Duplicate trade_id={} for {}, skipping",
                    report.trade_id,
                    report.symbol
                );
                return;
            }

            let Some(last_qty) = parse_spot_execution_report_quantity(
                report,
                &report.last_filled_qty,
                size_precision,
                "last_filled_qty",
            ) else {
                return;
            };
            let Some(last_px) = parse_spot_execution_report_price(
                report,
                &report.last_filled_price,
                price_precision,
                "last_filled_price",
            ) else {
                return;
            };
            let Some(commission) =
                parse_spot_execution_report_decimal(report, &report.commission, "commission")
            else {
                return;
            };
            let commission_currency = report
                .commission_asset
                .as_ref()
                .map_or_else(Currency::USDT, |a| {
                    Currency::get_or_create_crypto(a.as_str())
                });
            let commission_money = match Money::from_decimal(commission, commission_currency) {
                Ok(money) => money,
                Err(e) => {
                    log::warn!(
                        "Failed to build Spot commission money for symbol={}, order_id={}, \
                        trade_id={}: {e}",
                        report.symbol,
                        report.order_id,
                        report.trade_id,
                    );
                    return;
                }
            };

            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
            );

            let liquidity_side = if report.is_maker {
                LiquiditySide::Maker
            } else {
                LiquiditySide::Taker
            };

            let Some(()) = emit_order_update_from_fill(
                report,
                identity,
                client_order_id,
                venue_order_id,
                account_id,
                price_precision,
                size_precision,
                ts_event,
                ts_init,
                emitter,
                state,
            ) else {
                return;
            };

            let filled = OrderFilled::new(
                emitter.trader_id(),
                identity.strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                TradeId::new(report.trade_id.to_string()),
                identity.order_side,
                identity.order_type,
                last_qty,
                last_px,
                quote_currency,
                liquidity_side,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                None,
                Some(commission_money),
                None,
            );

            state.insert_filled(client_order_id);
            emitter.send_order_event(OrderEventAny::Filled(filled));
            seen_trade_ids.lock().add(dedup_key);

            let cumulative_qty = parse_spot_execution_report_decimal(
                report,
                &report.cumulative_filled_qty,
                "cumulative_filled_qty",
            );
            let original_qty =
                parse_spot_execution_report_decimal(report, &report.original_qty, "original_qty");

            if let (Some(original_qty), Some(cumulative_qty)) = (original_qty, cumulative_qty)
                && original_qty <= cumulative_qty
                && (!identity.is_quote_quantity
                    || report.order_status == BinanceOrderStatus::Filled)
            {
                state.cleanup_terminal(client_order_id);
            }
        }
        BinanceSpotExecutionType::Replaced => {
            // Cancel-replace succeeded: the old order is being replaced.
            // The replacement NEW event follows with the new price/qty.
            log::debug!(
                "Order replaced: client_order_id={client_order_id}, venue_order_id={venue_order_id}"
            );
        }
        BinanceSpotExecutionType::Canceled | BinanceSpotExecutionType::TradePrevention => {
            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
            );
            let canceled = OrderCanceled::new(
                emitter.trader_id(),
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                Some(venue_order_id),
                Some(account_id),
                None,
            );

            if state.defer_replace_cancel(canceled) {
                return;
            }
            state.cleanup_terminal(client_order_id);
            emitter.send_order_event(OrderEventAny::Canceled(canceled));
        }
        BinanceSpotExecutionType::Expired => {
            ensure_accepted_emitted(
                client_order_id,
                account_id,
                venue_order_id,
                identity,
                emitter,
                state,
                ts_init,
            );
            state.cleanup_terminal(client_order_id);

            if treat_expired_as_canceled {
                let canceled = OrderCanceled::new(
                    emitter.trader_id(),
                    identity.strategy_id,
                    identity.instrument_id,
                    client_order_id,
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                );
                emitter.send_order_event(OrderEventAny::Canceled(canceled));
            } else {
                let expired = OrderExpired::new(
                    emitter.trader_id(),
                    identity.strategy_id,
                    identity.instrument_id,
                    client_order_id,
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                );
                emitter.send_order_event(OrderEventAny::Expired(expired));
            }
        }
        BinanceSpotExecutionType::Rejected => {
            let reason = if report.reject_reason.is_empty() {
                Ustr::from("Order rejected by venue")
            } else {
                Ustr::from(&report.reject_reason)
            };
            let due_post_only = report.time_in_force == BinanceTimeInForce::Gtx
                || (report.order_type == "LIMIT_MAKER"
                    && (report.reject_reason.is_empty() || report.reject_reason == "NONE"));
            state.cleanup_terminal(client_order_id);
            emitter.emit_order_rejected_event(
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                reason.as_str(),
                ts_init,
                due_post_only,
            );
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn emit_order_update_from_fill(
    report: &BinanceSpotExecutionReport,
    identity: &OrderIdentity,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    price_precision: u8,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) -> Option<()> {
    let quantity = parse_spot_execution_report_quantity(
        report,
        &report.original_qty,
        size_precision,
        "original_qty",
    )?;
    let cumulative_qty = parse_spot_execution_report_decimal(
        report,
        &report.cumulative_filled_qty,
        "cumulative_filled_qty",
    )?;

    if quantity.is_zero() || quantity.as_decimal() < cumulative_qty {
        log::warn!(
            "Invalid Spot order quantity for {client_order_id}: \
             original_qty={}, cumulative_filled_qty={cumulative_qty}",
            report.original_qty,
        );
        return None;
    }

    let (price, trigger_price) = if identity.is_quote_quantity {
        (Price::zero(price_precision), None)
    } else {
        let price =
            parse_spot_execution_report_price(report, &report.price, price_precision, "price")?;
        let stop_price =
            parse_spot_execution_report_decimal(report, &report.stop_price, "stop_price")?;

        let trigger_price = if stop_price > Decimal::ZERO {
            Some(parse_spot_execution_report_price(
                report,
                &report.stop_price,
                price_precision,
                "stop_price",
            )?)
        } else {
            None
        };

        (price, trigger_price)
    };

    if state.record_order_update_from_fill(
        client_order_id,
        venue_order_id,
        quantity,
        price,
        trigger_price,
        identity,
    ) != Some(true)
    {
        return Some(());
    }

    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        quantity,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        identity.price.map(|_| price),
        trigger_price,
        None,
        false,
    );
    emitter.send_order_event(OrderEventAny::Updated(updated));
    Some(())
}

fn parse_spot_execution_report_quantity(
    report: &BinanceSpotExecutionReport,
    raw: &str,
    precision: u8,
    field: &str,
) -> Option<Quantity> {
    match parse_required_quantity_at_precision(raw, precision, field) {
        Ok(value) => Some(value),
        Err(e) => {
            warn_invalid_spot_execution_report_field(report, field, &e);
            None
        }
    }
}

fn parse_spot_execution_report_price(
    report: &BinanceSpotExecutionReport,
    raw: &str,
    precision: u8,
    field: &str,
) -> Option<Price> {
    match parse_required_price_at_precision(raw, precision, field) {
        Ok(value) => Some(value),
        Err(e) => {
            warn_invalid_spot_execution_report_field(report, field, &e);
            None
        }
    }
}

fn parse_spot_execution_report_decimal(
    report: &BinanceSpotExecutionReport,
    raw: &str,
    field: &str,
) -> Option<Decimal> {
    match parse_required_decimal(raw, field) {
        Ok(value) => Some(value),
        Err(e) => {
            warn_invalid_spot_execution_report_field(report, field, &e);
            None
        }
    }
}

fn warn_invalid_spot_execution_report_field(
    report: &BinanceSpotExecutionReport,
    field: &str,
    error: &anyhow::Error,
) {
    log::warn!(
        "Failed to parse Spot execution report {field} for symbol={}, order_id={}, \
        trade_id={}, client_order_id={}: {error}",
        report.symbol,
        report.order_id,
        report.trade_id,
        report.client_order_id,
    );
}

/// Dispatches an untracked execution report as execution reports for reconciliation.
#[expect(clippy::too_many_arguments)]
fn dispatch_untracked_execution_report(
    report: &BinanceSpotExecutionReport,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    treat_expired_as_canceled: bool,
    state: &WsDispatchState,
    client_order_id: ClientOrderId,
    seen_trade_ids: &std::sync::Arc<Mutex<FifoCache<(Ustr, i64), DEDUP_CAPACITY>>>,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_init: UnixNanos,
) {
    let terminal = state.is_terminal(&client_order_id);
    if terminal && report.execution_type != BinanceSpotExecutionType::Trade {
        return;
    }

    match report.execution_type {
        BinanceSpotExecutionType::Unknown => {
            log::warn!("Skipping unknown Spot execution type for {}", report.symbol);
        }
        BinanceSpotExecutionType::Trade => {
            let dedup_key = (report.symbol, report.trade_id);
            let is_duplicate = state.has_trade(&client_order_id, &dedup_key, seen_trade_ids);

            if is_duplicate {
                log::debug!(
                    "Duplicate trade_id={} for {}, skipping",
                    report.trade_id,
                    report.symbol
                );
                return;
            }

            if !terminal {
                match parse_spot_exec_report_to_order_status(
                    report,
                    instrument_id,
                    price_precision,
                    size_precision,
                    account_id,
                    treat_expired_as_canceled,
                    ts_init,
                ) {
                    Ok(status) => emitter.send_order_status_report(status),
                    Err(e) => log::error!("Failed to parse order status report: {e}"),
                }
            }

            match parse_spot_exec_report_to_fill(
                report,
                instrument_id,
                price_precision,
                size_precision,
                account_id,
                ts_init,
            ) {
                Ok(fill) => {
                    emitter.send_fill_report(fill);
                    seen_trade_ids.lock().add(dedup_key);
                }
                Err(e) => log::error!("Failed to parse fill report: {e}"),
            }
        }
        BinanceSpotExecutionType::New
        | BinanceSpotExecutionType::Canceled
        | BinanceSpotExecutionType::Replaced
        | BinanceSpotExecutionType::Rejected
        | BinanceSpotExecutionType::Expired
        | BinanceSpotExecutionType::TradePrevention => {
            match parse_spot_exec_report_to_order_status(
                report,
                instrument_id,
                price_precision,
                size_precision,
                account_id,
                treat_expired_as_canceled,
                ts_init,
            ) {
                Ok(status) => emitter.send_order_status_report(status),
                Err(e) => log::error!("Failed to parse order status report: {e}"),
            }
        }
    }
}

// Checks for GTX (-5022) and spot LIMIT_MAKER (-2010 + specific message)
fn is_spot_post_only_rejection(error: &BinanceSpotHttpError) -> bool {
    match error {
        BinanceSpotHttpError::BinanceError { code, message, .. } => {
            *code == BINANCE_GTX_ORDER_REJECT_CODE
                || (*code == BINANCE_NEW_ORDER_REJECTED_CODE
                    && message == BINANCE_SPOT_POST_ONLY_REJECT_MSG)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        messages::{
            ExecutionEvent,
            execution::{CancelAllOrders, ExecutionReport},
        },
    };
    use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
    use nautilus_execution::reconciliation::{
        generate_reconciliation_order_pre_fill_events, reconcile_fill_report,
    };
    use nautilus_live::ExecutionClientCore;
    use nautilus_model::{
        enums::{
            AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, TimeInForce,
        },
        events::{OrderEventAny, order::spec::OrderFilledSpec},
        identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId, VenueOrderId},
        instruments::{InstrumentAny, stubs::currency_pair_ethusdt},
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        common::{
            consts::{
                BINANCE_CLIENT_ID, BINANCE_STATUS_UNKNOWN_CODE, BINANCE_UNEXPECTED_RESPONSE_CODE,
                BINANCE_VENUE,
            },
            enums::BinanceEnvironment,
        },
        config::BinanceExecutionClientConfig,
        spot::{
            http::models::BinanceCancelOrderListOrder,
            sbe::spot::{
                contingency_type::ContingencyType as SbeContingencyType,
                order_side::OrderSide as SbeOrderSide, order_type::OrderType as SbeOrderType,
                self_trade_prevention_mode::SelfTradePreventionMode as SbeStp,
                time_in_force::TimeInForce as SbeTimeInForce,
            },
            websocket::trading::user_data::{
                BinanceSpotAccountPositionMsg, BinanceSpotBalanceEntry,
            },
        },
    };

    #[rstest]
    #[case::unsupported_type(OrderType::MarketToLimit, false, false, Some(OrderDeniedReason::UnsupportedOrderType { order_type: OrderType::MarketToLimit }))]
    #[case::reduce_only(
        OrderType::Market,
        true,
        false,
        Some(OrderDeniedReason::UnsupportedReduceOnly)
    )]
    #[case::limit_quote_quantity(
        OrderType::Limit,
        false,
        true,
        Some(OrderDeniedReason::unsupported_quote_quantity())
    )]
    #[case::market_quote_quantity(OrderType::Market, false, true, None)]
    fn test_validate_order_fields(
        #[case] order_type: OrderType,
        #[case] reduce_only: bool,
        #[case] quote_quantity: bool,
        #[case] expected: Option<OrderDeniedReason>,
    ) {
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("1"))
            .price(Price::from("100"))
            .reduce_only(reduce_only)
            .quote_quantity(quote_quantity)
            .build();
        assert_eq!(validate_order(&order, false).err(), expected);
    }

    #[rstest]
    #[case::limit(
        false,
        Some(OrderDeniedReason::UnsupportedTimeInForce(TimeInForce::Day))
    )]
    #[case::maker(true, None)]
    fn test_validate_order_time_in_force_only_when_sent(
        #[case] post_only: bool,
        #[case] expected: Option<OrderDeniedReason>,
    ) {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .quantity(Quantity::from("1"))
            .price(Price::from("100"))
            .post_only(post_only)
            .time_in_force(TimeInForce::Day)
            .build();
        assert_eq!(validate_order(&order, false).err(), expected);

        if post_only {
            let params =
                build_new_order_params(&order, order.client_order_id(), true, false, false)
                    .unwrap();
            assert_eq!(params.time_in_force, None);
        }
    }

    #[rstest]
    #[case::live(BinanceEnvironment::Live, BINANCE_SPOT_SBE_WS_API_URL)]
    #[case::testnet(BinanceEnvironment::Testnet, BINANCE_SPOT_SBE_WS_API_TESTNET_URL)]
    #[case::demo(BinanceEnvironment::Demo, BINANCE_SPOT_SBE_WS_API_DEMO_URL)]
    fn test_resolve_ws_trading_url_uses_environment_default(
        #[case] environment: BinanceEnvironment,
        #[case] expected: &str,
    ) {
        assert_eq!(
            BinanceSpotExecutionClient::resolve_ws_trading_url(None, environment),
            expected
        );
    }

    #[rstest]
    fn test_resolve_ws_trading_url_preserves_override() {
        let expected = "wss://example.com/ws-api/v3";

        assert_eq!(
            BinanceSpotExecutionClient::resolve_ws_trading_url(
                Some(expected.to_string()),
                BinanceEnvironment::Testnet,
            ),
            expected
        );
    }

    #[rstest]
    fn test_dispatch_ws_trading_message_emits_cancel_rejected_and_clears_pending_request() {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let dispatch_state = create_tracked_dispatch_state(
            ClientOrderId::from("TEST"),
            InstrumentId::from("BTCUSDT.BINANCE"),
        );
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        dispatch_state.pending_requests.insert(
            "req-cancel".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id: ClientOrderId::from("TEST"),
                venue_order_id: Some(VenueOrderId::from("12345")),
                operation: PendingOperation::Cancel,
            },
        );

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::CancelRejected {
                request_id: "req-cancel".to_string(),
                status: 400,
                code: -2011,
                msg: "Unknown order sent".to_string(),
            },
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        assert!(dispatch_state.pending_requests.get("req-cancel").is_none());

        match rx
            .try_recv()
            .expect("Cancel rejection event should be emitted")
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
                assert_eq!(event.client_order_id, ClientOrderId::from("TEST"));
                assert_eq!(event.account_id, Some(AccountId::from("BINANCE-001")));
                assert!(event.reason.contains("code=-2011"));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    #[rstest]
    #[case::unexpected_response(
        400,
        BINANCE_UNEXPECTED_RESPONSE_CODE,
        "An unexpected response was received from the message bus"
    )]
    #[case::status_unknown(
        400,
        BINANCE_STATUS_UNKNOWN_CODE,
        "Timeout waiting for response from backend server"
    )]
    #[case::order_rate_limit_ip_ban(
        418,
        BINANCE_ORDER_RATE_LIMIT_CODE,
        "Too many new orders; current limit is 100 orders per 10 SECOND."
    )]
    #[case::order_rate_limit_server_error(
        500,
        BINANCE_ORDER_RATE_LIMIT_CODE,
        "Too many new orders; current limit is 100 orders per 10 SECOND."
    )]
    fn test_dispatch_ws_trading_message_unknown_status_keeps_order_registered(
        #[case] status: u16,
        #[case] code: i64,
        #[case] msg: &str,
    ) {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("TEST");
        let dispatch_state =
            create_tracked_dispatch_state(client_order_id, InstrumentId::from("BTCUSDT.BINANCE"));
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        dispatch_state.pending_requests.insert(
            "req-submit".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id,
                venue_order_id: None,
                operation: PendingOperation::Place,
            },
        );

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::OrderRejected {
                request_id: "req-submit".to_string(),
                status,
                code: code as i32,
                msg: msg.to_string(),
            },
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        assert!(dispatch_state.pending_requests.get("req-submit").is_none());
        assert!(
            dispatch_state
                .order_identities
                .get(&client_order_id)
                .is_some()
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::post_only(
        400,
        BINANCE_NEW_ORDER_REJECTED_CODE as i32,
        BINANCE_SPOT_POST_ONLY_REJECT_MSG,
        true
    )]
    #[case::order_rate_limit(
        429,
        BINANCE_ORDER_RATE_LIMIT_CODE as i32,
        "Too many new orders; current limit is 100 orders per 10 SECOND.",
        false
    )]
    fn test_dispatch_ws_trading_message_definite_submit_rejection_emits_order_rejected(
        #[case] status: u16,
        #[case] code: i32,
        #[case] msg: &str,
        #[case] due_post_only: bool,
    ) {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("TEST");
        let dispatch_state =
            create_tracked_dispatch_state(client_order_id, InstrumentId::from("BTCUSDT.BINANCE"));
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        dispatch_state.pending_requests.insert(
            "req-submit".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id,
                venue_order_id: None,
                operation: PendingOperation::Place,
            },
        );

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::OrderRejected {
                request_id: "req-submit".to_string(),
                status,
                code,
                msg: msg.to_string(),
            },
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        assert!(dispatch_state.pending_requests.get("req-submit").is_none());
        assert!(
            dispatch_state
                .order_identities
                .get(&client_order_id)
                .is_none()
        );

        let expected_reason = format!("code={code}: {msg}");

        match rx
            .try_recv()
            .expect("OrderRejected event should be emitted")
        {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.account_id, AccountId::from("BINANCE-001"));
                assert_eq!(event.reason.as_str(), expected_reason);
                assert_eq!(event.due_post_only, due_post_only);
            }
            other => panic!("Expected OrderRejected event, was {other:?}"),
        }
    }

    #[rstest]
    fn test_dispatch_ws_trading_message_emits_modify_rejected_and_clears_pending_request() {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let dispatch_state = create_tracked_dispatch_state(
            ClientOrderId::from("TEST"),
            InstrumentId::from("BTCUSDT.BINANCE"),
        );
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        dispatch_state.pending_requests.insert(
            "req-modify".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id: ClientOrderId::from("TEST"),
                venue_order_id: Some(VenueOrderId::from("12345")),
                operation: PendingOperation::Modify,
            },
        );

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::CancelReplaceRejected {
                request_id: "req-modify".to_string(),
                status: 400,
                code: -2021,
                msg: "Order cancel-replace partially failed".to_string(),
            },
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        assert!(dispatch_state.pending_requests.get("req-modify").is_none());

        match rx
            .try_recv()
            .expect("Modify rejection event should be emitted")
        {
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
                assert_eq!(event.client_order_id, ClientOrderId::from("TEST"));
                assert_eq!(event.account_id, Some(AccountId::from("BINANCE-001")));
                assert!(event.reason.contains("code=-2021"));
            }
            other => panic!("Expected ModifyRejected event, was {other:?}"),
        }
    }

    fn dispatch_account_position(
        position: BinanceSpotAccountPositionMsg,
    ) -> tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent> {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let dispatch_state = WsDispatchState::default();
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::AccountPosition(position),
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        rx
    }

    fn account_position(balances: Vec<BinanceSpotBalanceEntry>) -> BinanceSpotAccountPositionMsg {
        BinanceSpotAccountPositionMsg {
            event_type: "outboundAccountPosition".to_string(),
            event_time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_000,
            balances,
        }
    }

    #[rstest]
    fn test_dispatch_account_position_emits_exact_balance() {
        let position = account_position(vec![BinanceSpotBalanceEntry {
            asset: Ustr::from("BTC"),
            free: Decimal::from(1),
            locked: Decimal::from(2),
        }]);

        let mut rx = dispatch_account_position(position);

        match rx.try_recv().expect("account state should be emitted") {
            ExecutionEvent::Account(state) => {
                assert_eq!(state.balances.len(), 1);
                assert_eq!(state.balances[0].total.as_decimal(), Decimal::from(3));
                assert_eq!(state.balances[0].locked.as_decimal(), Decimal::from(2));
            }
            other => panic!("Expected account state, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_account_position_does_not_emit_partial_state() {
        let position = account_position(vec![
            BinanceSpotBalanceEntry {
                asset: Ustr::from("BTC"),
                free: Decimal::from(1),
                locked: Decimal::ZERO,
            },
            BinanceSpotBalanceEntry {
                asset: Ustr::from("ETH"),
                free: Decimal::from(i64::MAX),
                locked: Decimal::ZERO,
            },
        ]);

        let mut rx = dispatch_account_position(position);

        assert!(rx.try_recv().is_err());
    }

    fn create_test_emitter(
        clock: &'static AtomicTime,
    ) -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            AccountId::from("BINANCE-001"),
            AccountType::Cash,
            None,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        (emitter, rx)
    }

    fn create_test_http_client(clock: &'static AtomicTime) -> BinanceSpotHttpClient {
        let client = BinanceSpotHttpClient::new(
            BinanceEnvironment::Live,
            clock,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("Test HTTP client should be created");
        client.cache_instruments(vec![
            nautilus_model::instruments::stubs::currency_pair_ethusdt().into(),
            nautilus_model::instruments::stubs::currency_pair_btcusdt().into(),
        ]);
        client
    }

    fn create_tracked_dispatch_state(
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
    ) -> WsDispatchState {
        let dispatch_state = WsDispatchState::default();
        dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("TEST-STRATEGY"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                price: None,
                quantity: Quantity::from("1"),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );
        dispatch_state
    }

    fn create_list_status_state(status: &BinanceSpotListStatus) -> (Cache, WsDispatchState) {
        let mut cache = Cache::default();
        let state = WsDispatchState::default();

        for child in &status.orders {
            let client_order_id = ClientOrderId::from(child.client_order_id.as_str());
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(TraderId::from("TESTER-001"))
                .strategy_id(StrategyId::from("TEST-STRATEGY"))
                .client_order_id(client_order_id)
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.001000"))
                .price(Price::from("50000.00"))
                .build();
            order
                .apply(TestOrderEventStubs::submitted(
                    &order,
                    AccountId::from("BINANCE-001"),
                ))
                .unwrap();
            state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    instrument_id: order.instrument_id(),
                    strategy_id: order.strategy_id(),
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    price: order.price(),
                    quantity: order.quantity(),
                    is_quote_quantity: false,
                    venue_position_id: None,
                },
            );

            cache.add_order(order, None, None, false).unwrap();
        }

        (cache, state)
    }

    fn list_status_fixture(rejected: bool) -> BinanceSpotListStatus {
        let name = if rejected { "rejected" } else { "executing" };
        let bytes = crate::common::testing::load_fixture_bytes(&format!(
            "spot/user_data_sbe/list_status_{name}.sbe"
        ));
        crate::spot::websocket::trading::decode_sbe::decode_list_status(&bytes).unwrap()
    }

    #[rstest]
    #[case::list_before_report(false)]
    #[case::report_before_list(true)]
    fn test_dispatch_list_status_acceptance_ordering(
        #[case] report_first: bool,
        #[values(false, true)] filled: bool,
    ) {
        let status = list_status_fixture(false);
        let (mut cache, state) = create_list_status_state(&status);
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_734_300_000_999_888_000_u64);
        let seen = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );

        let reports: Vec<_> = status
            .orders
            .iter()
            .map(|child| {
                let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
                report.symbol = child.symbol;
                report.order_id = child.order_id;
                report.client_order_id = child.client_order_id.clone();
                report.original_qty = "0.001000".to_owned();
                report.price = "50000.00".to_owned();
                report.stop_price = "0".to_owned();
                report
            })
            .collect();

        let dispatch = |report: &BinanceSpotExecutionReport| {
            dispatch_execution_report(
                report, &emitter, &client, account_id, false, &state, &seen, ts_init,
            );
        };

        if report_first {
            dispatch(&reports[0]);
        }

        dispatch_list_status(&status, &emitter, account_id, &state, ts_init);
        dispatch_list_status(&status, &emitter, account_id, &state, ts_init);

        for report in &reports {
            dispatch(report);
            dispatch(report);
        }

        for (index, report) in reports.iter().enumerate() {
            let mut terminal = report.clone();

            terminal.execution_type = if filled {
                BinanceSpotExecutionType::Trade
            } else {
                BinanceSpotExecutionType::Canceled
            };

            terminal.order_status = if filled {
                BinanceOrderStatus::Filled
            } else {
                BinanceOrderStatus::Canceled
            };

            terminal.last_filled_qty = "0.001000".to_owned();
            terminal.cumulative_filled_qty = "0.001000".to_owned();
            terminal.last_filled_price = "50000.00".to_owned();
            terminal.trade_id = 9000 + index as i64;
            terminal.commission = "0.00000100".to_owned();
            terminal.commission_asset = Some(Ustr::from("BTC"));
            dispatch(&terminal);
        }

        dispatch_list_status(&status, &emitter, account_id, &state, ts_init);
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 4);

        for (index, event) in events.iter().enumerate() {
            let ExecutionEvent::Order(event) = event else {
                panic!("Expected order event");
            };

            if index < 2 {
                let OrderEventAny::Accepted(accepted) = event else {
                    panic!("Expected acceptance");
                };

                assert_eq!(
                    accepted.client_order_id.as_str(),
                    status.orders[index].client_order_id
                );
                assert_eq!(
                    accepted.venue_order_id.as_str(),
                    status.orders[index].order_id.to_string()
                );
                assert_eq!(accepted.account_id, account_id);
                assert_eq!(accepted.trader_id, TraderId::from("TESTER-001"));
                assert_eq!(accepted.ts_init, ts_init);
                assert_eq!(
                    accepted.ts_event,
                    if report_first && index == 0 {
                        UnixNanos::from_millis_checked(reports[0].event_time).unwrap()
                    } else {
                        UnixNanos::from_micros_checked(status.transaction_time_us).unwrap()
                    }
                );
                assert_eq!(accepted.strategy_id, StrategyId::from("TEST-STRATEGY"));
                assert_eq!(
                    accepted.instrument_id,
                    InstrumentId::from("BTCUSDT.BINANCE")
                );
                assert!(!accepted.reconciliation);
            } else {
                assert_eq!(
                    event.client_order_id().as_str(),
                    status.orders[index - 2].client_order_id
                );
                assert!(matches!(event, OrderEventAny::Filled(_)) == filled);
            }

            cache.update_order(event).unwrap();
        }

        for child in &status.orders {
            let cid = ClientOrderId::from(child.client_order_id.as_str());
            let venue_id = VenueOrderId::from(child.order_id.to_string());
            let order = cache.order(&cid).unwrap();
            assert_eq!(
                order.status(),
                if filled {
                    OrderStatus::Filled
                } else {
                    OrderStatus::Canceled
                }
            );
            assert_eq!(order.venue_order_id(), Some(venue_id));
            assert_eq!(order.account_id(), Some(account_id));
            assert_eq!(cache.client_order_id(&venue_id), Some(&cid));
            assert!(!state.has_emitted_accepted(&cid));
            assert!(!state.has_filled(&cid));
        }

        assert!(state.order_identities.is_empty());
        assert!(state.order_lists.is_empty());
        assert!(state.pending_requests.is_empty());
    }

    #[rstest]
    #[case::list_first(false)]
    #[case::http_first(true)]
    fn test_dispatch_list_status_rejection_once(#[case] http_first: bool) {
        let status = list_status_fixture(true);
        let (mut cache, state) = create_list_status_state(&status);
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);

        let orders: Vec<_> = status
            .orders
            .iter()
            .map(|child| {
                cache
                    .order(&ClientOrderId::from(child.client_order_id.as_str()))
                    .unwrap()
                    .clone()
            })
            .collect();

        for child in &status.orders {
            state.pending_requests.insert(
                child.client_order_id.clone(),
                PendingRequest {
                    command_id: None,
                    client_order_id: ClientOrderId::from(child.client_order_id.as_str()),
                    venue_order_id: None,
                    operation: PendingOperation::Place,
                },
            );
        }

        let http_reject = || {
            let error = BinanceSpotHttpError::BinanceError {
                code: -2010,
                message: "INSUFFICIENT_BALANCES".to_owned(),
                status: 400,
                retry_after: None,
            };

            assert!(
                handle_spot_order_list_submit_error(
                    &emitter,
                    &state,
                    AccountId::from("BINANCE-001"),
                    clock,
                    &orders,
                    error
                )
                .is_err()
            );
        };

        if http_first {
            http_reject();
        }

        for _ in 0..2 {
            dispatch_list_status(
                &status,
                &emitter,
                AccountId::from("BINANCE-001"),
                &state,
                clock.get_time_ns(),
            );
        }

        if !http_first {
            http_reject();
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);

        for (index, event) in events.iter().enumerate() {
            let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
                panic!("Expected rejection");
            };

            assert_eq!(
                rejected.client_order_id.as_str(),
                status.orders[index].client_order_id
            );
            assert_eq!(
                rejected.reason.as_str(),
                if http_first {
                    "submit-order-list-error: Binance error -2010 (HTTP 400): INSUFFICIENT_BALANCES"
                } else {
                    "INSUFFICIENT_BALANCES"
                }
            );
            assert_eq!(rejected.trader_id, TraderId::from("TESTER-001"));
            assert_eq!(rejected.strategy_id, StrategyId::from("TEST-STRATEGY"));
            assert_eq!(
                rejected.instrument_id,
                InstrumentId::from("BTCUSDT.BINANCE")
            );
            assert_eq!(rejected.account_id, AccountId::from("BINANCE-001"));
            assert!(!rejected.reconciliation);
            assert!(!rejected.due_post_only);
            cache
                .update_order(&OrderEventAny::Rejected(rejected.clone()))
                .unwrap();
        }

        for child in &status.orders {
            assert_eq!(
                cache
                    .order(&ClientOrderId::from(child.client_order_id.as_str()))
                    .unwrap()
                    .status(),
                OrderStatus::Rejected
            );
        }

        assert!(state.order_identities.is_empty());
        assert!(state.pending_requests.is_empty());
        assert!(state.order_lists.is_empty());
    }

    #[rstest]
    fn test_dispatch_list_status_untracked_and_aggregate_terminal() {
        let mut status = list_status_fixture(false);
        let (_cache, state) = create_list_status_state(&status);
        let first = ClientOrderId::from(status.orders[0].client_order_id.as_str());
        let second = ClientOrderId::from(status.orders[1].client_order_id.as_str());
        state.order_identities.remove(&second);
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );
        status.list_status_type = SbeListStatusType::AllDone;
        status.list_order_status = SbeListOrderStatus::AllDone;
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );
        status.list_status_type = SbeListStatusType::Response;
        status.list_order_status = SbeListOrderStatus::Reject;
        status.reject_reason = "INSUFFICIENT_BALANCES".to_owned();
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Accepted(event)) if event.client_order_id == first)
        );
        assert!(state.order_identities.contains_key(&first));
        assert!(!state.order_identities.contains_key(&second));
        assert_eq!(state.order_lists.len(), 1);
    }

    #[rstest]
    fn test_dispatch_list_status_rejection_after_execution_report() {
        let status = list_status_fixture(true);
        let (mut cache, state) = create_list_status_state(&status);
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let seen = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let first = &status.orders[0];
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        report.symbol = first.symbol;
        report.order_id = first.order_id;
        report.client_order_id = first.client_order_id.clone();
        report.execution_type = BinanceSpotExecutionType::Rejected;
        report.order_status = BinanceOrderStatus::Rejected;
        report.reject_reason = "INSUFFICIENT_BALANCES".to_owned();
        dispatch_execution_report(
            &report,
            &emitter,
            &client,
            AccountId::from("BINANCE-001"),
            false,
            &state,
            &seen,
            clock.get_time_ns(),
        );
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);

        for (index, event) in events.iter().enumerate() {
            let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
                panic!("Expected rejection");
            };

            assert_eq!(
                rejected.client_order_id.as_str(),
                status.orders[index].client_order_id
            );
            assert_eq!(rejected.reason.as_str(), "INSUFFICIENT_BALANCES");
            cache
                .update_order(&OrderEventAny::Rejected(rejected.clone()))
                .unwrap();
        }

        assert!(state.order_identities.is_empty());
        assert!(state.order_lists.is_empty());
        assert!(state.pending_requests.is_empty());

        for child in &status.orders {
            assert_eq!(
                cache
                    .order(&ClientOrderId::from(child.client_order_id.as_str()))
                    .unwrap()
                    .status(),
                OrderStatus::Rejected
            );
        }
    }

    #[rstest]
    fn test_dispatch_list_status_acceptance_survives_fifo_turnover() {
        let status = list_status_fixture(false);
        let (_cache, state) = create_list_status_state(&status);
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );

        for index in 0..10_001 {
            state.insert_accepted(ClientOrderId::from(format!("unrelated-{index}")));
        }

        for child in &status.orders {
            let cid = ClientOrderId::from(child.client_order_id.as_str());
            let identity = state.order_identities.get(&cid).unwrap().clone();
            ensure_accepted_emitted(
                cid,
                AccountId::from("BINANCE-001"),
                VenueOrderId::from(child.order_id.to_string()),
                &identity,
                &emitter,
                &state,
                clock.get_time_ns(),
            );
        }

        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );

        for child in &status.orders {
            let cid = ClientOrderId::from(child.client_order_id.as_str());
            assert!(state.has_emitted_accepted(&cid));
            let list = state.order_lists.get(&cid).unwrap();
            assert_eq!(list.order_list_id, status.order_list_id);
            assert_eq!(list.venue_order_id.as_str(), child.order_id.to_string());
            assert!(!list.execution_report_seen);
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);

        for (index, event) in events.iter().enumerate() {
            assert!(
                matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(event)) if event.client_order_id.as_str() == status.orders[index].client_order_id)
            );
        }
    }

    #[rstest]
    fn test_dispatch_list_status_preserves_replacement_update() {
        let status = list_status_fixture(false);
        let (mut cache, state) = create_list_status_state(&status);
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let seen = Arc::new(Mutex::new(FifoCache::new()));
        dispatch_list_status(
            &status,
            &emitter,
            AccountId::from("BINANCE-001"),
            &state,
            clock.get_time_ns(),
        );
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let child = &status.orders[0];
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        report.client_order_id = child.client_order_id.clone();
        report.symbol = child.symbol;
        report.order_id = child.order_id + 1;
        report.original_qty = "0.002000".to_owned();
        report.price = "49999.00".to_owned();
        report.stop_price = "0".to_owned();
        dispatch_execution_report(
            &report,
            &emitter,
            &client,
            AccountId::from("BINANCE-001"),
            false,
            &state,
            &seen,
            clock.get_time_ns(),
        );
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 3);

        for event in &events {
            let ExecutionEvent::Order(event) = event else {
                panic!("Expected order event");
            };

            cache.update_order(event).unwrap();
        }

        let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[2] else {
            panic!("Expected replacement update");
        };

        assert_eq!(updated.client_order_id.as_str(), child.client_order_id);
        assert_eq!(updated.quantity, Quantity::from("0.002000"));
        assert_eq!(updated.price, Some(Price::from("49999.00")));
        assert_eq!(
            updated.venue_order_id,
            Some(VenueOrderId::from(report.order_id.to_string()))
        );
        let order = cache.order(&updated.client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.quantity(), updated.quantity);
        assert_eq!(order.price(), updated.price);
        assert_eq!(order.venue_order_id(), updated.venue_order_id);
    }

    fn create_cancel_order_list_response(
        children: &[(ClientOrderId, i64)],
    ) -> BinanceCancelOpenOrdersResponse {
        let symbol = "BTCUSDT";
        let order_list_id = 44;
        let orders = children
            .iter()
            .map(|(client_order_id, order_id)| BinanceCancelOrderListOrder {
                symbol: symbol.to_string(),
                order_id: *order_id,
                client_order_id: encode_broker_id(client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID),
            })
            .collect();
        let order_reports = children
            .iter()
            .map(|(client_order_id, order_id)| BinanceCancelOrderResponse {
                price_exponent: -8,
                qty_exponent: -8,
                order_id: *order_id,
                order_list_id: Some(order_list_id),
                transact_time: 1_734_300_000_000_000,
                price_mantissa: 100_000_000_000,
                orig_qty_mantissa: 10_000_000,
                executed_qty_mantissa: 0,
                cummulative_quote_qty_mantissa: 0,
                status: SbeOrderStatus::Canceled,
                time_in_force: SbeTimeInForce::Gtc,
                order_type: SbeOrderType::Limit,
                side: SbeOrderSide::Sell,
                self_trade_prevention_mode: SbeStp::None,
                client_order_id: "cancel-list".to_string(),
                orig_client_order_id: encode_broker_id(
                    client_order_id,
                    BINANCE_NAUTILUS_SPOT_BROKER_ID,
                ),
                symbol: symbol.to_string(),
            })
            .collect();
        BinanceCancelOpenOrdersResponse::OrderList(BinanceCancelOrderListResponse {
            order_list_id,
            contingency_type: SbeContingencyType::Oco,
            list_status_type: SbeListStatusType::AllDone,
            list_order_status: SbeListOrderStatus::AllDone,
            transaction_time: 1_734_300_000_000_000,
            list_client_order_id: "list-44".to_string(),
            symbol: symbol.to_string(),
            orders,
            order_reports,
        })
    }

    #[rstest]
    fn test_dispatch_order_list_canceled_emits_ordered_events_once_and_cleans_state() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let account_id = AccountId::from("BINANCE-001");
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let first = ClientOrderId::from("O-20200101-000000-001-001-1");
        let second = ClientOrderId::from("O-20200101-000000-002-002-2");
        let state = create_tracked_dispatch_state(first, instrument_id);
        state.order_identities.insert(
            second,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("TEST-STRATEGY"),
                order_side: OrderSide::Sell,
                order_type: OrderType::Limit,
                price: None,
                quantity: Quantity::from("1"),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );

        for (request_id, client_order_id) in [("cancel-1", first), ("cancel-2", second)] {
            state.pending_requests.insert(
                request_id.to_string(),
                PendingRequest {
                    command_id: None,
                    client_order_id,
                    venue_order_id: None,
                    operation: PendingOperation::Cancel,
                },
            );
        }

        let prepared = prepare_cancel_all_orders(vec![create_cancel_order_list_response(&[
            (first, 111),
            (second, 222),
        ])])
        .unwrap();

        for canceled_order in &prepared {
            dispatch_order_list_canceled(
                canceled_order,
                &emitter,
                account_id,
                &state,
                clock.get_time_ns(),
            );
        }

        for canceled_order in &prepared {
            dispatch_order_list_canceled(
                canceled_order,
                &emitter,
                account_id,
                &state,
                clock.get_time_ns(),
            );
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 4);

        for (accepted_index, canceled_index, client_order_id) in [(0, 1, first), (2, 3, second)] {
            assert!(matches!(
                &events[accepted_index],
                ExecutionEvent::Order(OrderEventAny::Accepted(event))
                    if event.client_order_id == client_order_id
            ));
            assert!(matches!(
                &events[canceled_index],
                ExecutionEvent::Order(OrderEventAny::Canceled(event))
                    if event.client_order_id == client_order_id
            ));
        }
        assert!(state.order_identities.is_empty());
        assert!(state.pending_requests.is_empty());
        assert!(!state.has_emitted_accepted(&first));
        assert!(!state.has_emitted_accepted(&second));
        assert!(state.is_terminal(&first));
        assert!(state.is_terminal(&second));
    }

    #[rstest]
    #[case::matching_target("111", true)]
    #[case::mismatched_target("222", false)]
    fn test_ws_cancel_replace_list_ack_cancels_only_siblings(
        #[case] expected_venue_id: &str,
        #[case] valid: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let target = ClientOrderId::from("replace-target");
        let sibling = ClientOrderId::from("cancel-sibling");
        let state = create_tracked_dispatch_state(target, instrument_id);
        let sibling_identity = state.order_identities.get(&target).unwrap().value().clone();
        state.order_identities.insert(sibling, sibling_identity);
        state.insert_accepted(sibling);
        state.pending_requests.insert(
            "replace-request".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id: target,
                venue_order_id: Some(VenueOrderId::from(expected_venue_id)),
                operation: PendingOperation::Modify,
            },
        );

        state.begin_replace(target, VenueOrderId::from("111"));

        let BinanceCancelOpenOrdersResponse::OrderList(response) =
            create_cancel_order_list_response(&[(target, 111), (sibling, 222)])
        else {
            panic!("Expected order list fixture");
        };

        let untracked = dispatch_cancel_replace_accepted(
            "replace-request",
            333,
            target.as_str(),
            response.clone(),
            &emitter,
            &state,
            clock.get_time_ns(),
        );
        let duplicate = dispatch_cancel_replace_accepted(
            "replace-request",
            333,
            target.as_str(),
            response,
            &emitter,
            &state,
            clock.get_time_ns(),
        );

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        if valid {
            let [ExecutionEvent::Order(OrderEventAny::Canceled(event))] = events.as_slice() else {
                panic!("Expected one sibling cancellation, received {events:?}");
            };

            assert_eq!(event.client_order_id, sibling);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::from("222")));
        } else {
            assert!(events.is_empty());
        }

        assert!(untracked.is_empty());
        assert!(duplicate.is_empty());
        assert!(state.order_identities.contains_key(&target));
        assert!(!state.is_terminal(&target));
        assert_eq!(state.is_terminal(&sibling), valid);
        assert!(state.pending_requests.is_empty());
    }

    #[rstest]
    #[case::matching(Some(44), "111", true)]
    #[case::conflicting_list(Some(45), "111", false)]
    #[case::conflicting_list_child(Some(44), "222", false)]
    #[case::conflicting_current_order(None, "222", false)]
    fn test_dispatch_order_list_canceled_checks_tracked_identity(
        #[case] order_list_id: Option<i64>,
        #[case] venue_order_id: &str,
        #[case] matches: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let client_order_id = ClientOrderId::from("cancel-sibling");
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        if let Some(order_list_id) = order_list_id {
            state.order_lists.insert(
                client_order_id,
                OrderListIdentity {
                    order_list_id,
                    venue_order_id: VenueOrderId::from(venue_order_id),
                    execution_report_seen: true,
                },
            );
        } else {
            assert_eq!(
                state.record_order_update(
                    client_order_id,
                    VenueOrderId::from(venue_order_id),
                    Quantity::from("1"),
                    Price::from("10"),
                    None,
                ),
                Some(true),
            );
        }

        let prepared = prepare_cancel_all_orders([create_cancel_order_list_response(&[(
            client_order_id,
            111,
        )])])
        .unwrap();

        dispatch_order_list_canceled(
            &prepared[0],
            &emitter,
            emitter.account_id(),
            &state,
            clock.get_time_ns(),
        );

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        if matches {
            let [ExecutionEvent::Order(OrderEventAny::Canceled(event))] = events.as_slice() else {
                panic!("Expected one sibling cancellation, received {events:?}");
            };

            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::from("111")));
        } else {
            assert!(events.is_empty());
        }

        assert_eq!(state.is_terminal(&client_order_id), matches);
        assert_eq!(
            state.order_identities.contains_key(&client_order_id),
            !matches
        );
        assert_eq!(
            state.order_lists.contains_key(&client_order_id),
            order_list_id.is_some() && !matches
        );
    }

    #[rstest]
    fn test_dispatch_http_cancel_list_does_not_fall_back_after_identity_rejection() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let client_order_id = ClientOrderId::from("cancel-target");
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        let venue_order_id = VenueOrderId::from("111");
        state.order_lists.insert(
            client_order_id,
            OrderListIdentity {
                order_list_id: 45,
                venue_order_id,
                execution_report_seen: true,
            },
        );

        let command = CancelOrder::new(
            emitter.trader_id(),
            Some(*BINANCE_CLIENT_ID),
            state
                .order_identities
                .get(&client_order_id)
                .unwrap()
                .strategy_id,
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let BinanceCancelOpenOrdersResponse::OrderList(response) =
            create_cancel_order_list_response(&[(client_order_id, 111)])
        else {
            panic!("Expected order list fixture");
        };

        let untracked = dispatch_http_cancel(
            &command,
            venue_order_id,
            Some(response),
            &emitter,
            &state,
            &Mutex::new(()),
            clock.get_time_ns(),
        )
        .unwrap();

        assert!(untracked.is_empty());
        assert!(rx.try_recv().is_err());
        assert!(!state.is_terminal(&client_order_id));
        assert!(state.order_identities.contains_key(&client_order_id));
        assert!(state.order_lists.contains_key(&client_order_id));
    }

    #[rstest]
    fn test_prepare_cancel_order_list_rejects_mismatched_child_without_events() {
        let clock = get_atomic_clock_realtime();
        let (_emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-001-001-1");
        let mut response = create_cancel_order_list_response(&[(client_order_id, 111)]);
        let BinanceCancelOpenOrdersResponse::OrderList(order_list) = &mut response else {
            unreachable!();
        };
        order_list.order_reports[0].orig_client_order_id = encode_broker_id(
            &ClientOrderId::from("OTHER"),
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
        );

        let error = prepare_cancel_all_orders(vec![response]).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("does not match its order identity")
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_prepare_cancel_order_list_rejects_non_canceled_child_without_state_change() {
        let clock = get_atomic_clock_realtime();
        let (_emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-001-001-1");
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        let mut response = create_cancel_order_list_response(&[(client_order_id, 111)]);
        let BinanceCancelOpenOrdersResponse::OrderList(order_list) = &mut response else {
            unreachable!();
        };
        order_list.order_reports[0].status = SbeOrderStatus::Filled;

        let error = prepare_cancel_all_orders(vec![response]).unwrap_err();

        assert!(error.to_string().contains("reports status Filled"));
        assert!(state.order_identities.contains_key(&client_order_id));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_order_list_canceled_concurrent_duplicate_emits_once() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let account_id = AccountId::from("BINANCE-001");
        let client_order_id = ClientOrderId::from("O-20200101-000000-001-001-1");
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        let prepared = prepare_cancel_all_orders(vec![create_cancel_order_list_response(&[(
            client_order_id,
            111,
        )])])
        .unwrap();

        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    dispatch_order_list_canceled(
                        &prepared[0],
                        &emitter,
                        account_id,
                        &state,
                        clock.get_time_ns(),
                    );
                });
            }
        });

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_order_id
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Canceled(event))
                if event.client_order_id == client_order_id
        ));
        assert!(state.order_identities.is_empty());
    }

    #[rstest]
    fn test_http_submit_success_defers_acceptance_to_user_stream() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let dispatch_state = Arc::new(create_tracked_dispatch_state(
            client_order_id,
            instrument_id,
        ));
        handle_spot_order_submit_success(client_order_id, VenueOrderId::from("12345678"));

        assert!(!dispatch_state.has_emitted_accepted(&client_order_id));
        assert!(rx.try_recv().is_err());
        let new_json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let report: BinanceSpotExecutionReport = serde_json::from_str(&new_json).unwrap();
        let identity = dispatch_state
            .order_identities
            .get(&client_order_id)
            .unwrap()
            .clone();
        dispatch_tracked_execution_report(
            &report,
            &emitter,
            AccountId::from("BINANCE-001"),
            false,
            &dispatch_state,
            &Arc::new(Mutex::new(FifoCache::new())),
            client_order_id,
            &identity,
            instrument_id,
            2,
            8,
            Currency::USDT(),
            clock.get_time_ns(),
        );

        assert!(matches!(
            rx.try_recv(),
            Ok(ExecutionEvent::Order(OrderEventAny::Accepted(event)))
                if event.client_order_id == client_order_id
                    && event.venue_order_id == VenueOrderId::from("12345678")
        ));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::gtx(
        BinanceSpotHttpError::BinanceError {
            code: BINANCE_GTX_ORDER_REJECT_CODE,
            message: "Order would immediately trigger.".to_string(),
            status: 400,
            retry_after: None,
        },
        true,
    )]
    #[case::spot_post_only(
        BinanceSpotHttpError::BinanceError {
            code: BINANCE_NEW_ORDER_REJECTED_CODE,
            message: BINANCE_SPOT_POST_ONLY_REJECT_MSG.to_string(),
            status: 400,
            retry_after: None,
        },
        true,
    )]
    #[case::new_order_rejected_other_message(
        BinanceSpotHttpError::BinanceError {
            code: BINANCE_NEW_ORDER_REJECTED_CODE,
            message: "Insufficient balance.".to_string(),
            status: 400,
            retry_after: None,
        },
        false,
    )]
    #[case::unrelated_code(
        BinanceSpotHttpError::BinanceError {
            code: -2011,
            message: "Unknown order sent.".to_string(),
            status: 400,
            retry_after: None,
        },
        false,
    )]
    #[case::non_binance_error(
        BinanceSpotHttpError::NetworkError("connection reset".to_string()),
        false,
    )]
    fn test_is_spot_post_only_rejection(
        #[case] error: BinanceSpotHttpError,
        #[case] expected: bool,
    ) {
        assert_eq!(is_spot_post_only_rejection(&error), expected);
    }

    #[rstest]
    #[case::filled(BinanceSpotExecutionType::Trade)]
    #[case::canceled(BinanceSpotExecutionType::Canceled)]
    #[case::expired(BinanceSpotExecutionType::Expired)]
    #[case::rejected(BinanceSpotExecutionType::Rejected)]
    #[case::prevented(BinanceSpotExecutionType::TradePrevention)]
    fn test_terminal_execution_report_replay(#[case] terminal_type: BinanceSpotExecutionType) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let cid = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let state = create_tracked_dispatch_state(cid, instrument_id);
        let seen = state.seen_trade_ids();
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        report.execution_type = terminal_type;
        let ts_init = UnixNanos::from(1_734_300_000_999_888_000_u64);

        let dispatch = |report: &BinanceSpotExecutionReport| {
            dispatch_execution_report(
                report,
                &emitter,
                &client,
                AccountId::from("BINANCE-001"),
                false,
                &state,
                &seen,
                ts_init,
            );
        };

        dispatch(&report);
        let initial: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            initial.len(),
            if terminal_type == BinanceSpotExecutionType::Rejected {
                1
            } else {
                2
            }
        );
        assert!(!state.order_identities.contains_key(&cid));
        assert!(state.is_terminal(&cid));

        dispatch(&report);
        let mut stale = report.clone();
        stale.execution_type = BinanceSpotExecutionType::New;
        dispatch(&stale);
        assert!(rx.try_recv().is_err());

        let mut late = report;
        late.execution_type = BinanceSpotExecutionType::Trade;
        late.trade_id += 1;
        late.last_filled_qty = "0.12345".to_owned();
        late.last_filled_price = "2501.23".to_owned();
        let mut malformed = late.clone();
        malformed.last_filled_price = "invalid".to_owned();
        dispatch(&malformed);
        assert!(rx.try_recv().is_err());
        dispatch(&late);
        dispatch(&late);
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 1);

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = &events[0] else {
            panic!("Expected only a late fill report");
        };

        let expected = FillReport::new(
            AccountId::from("BINANCE-001"),
            instrument_id,
            VenueOrderId::from("12345678"),
            TradeId::from("98765433"),
            OrderSide::Buy,
            Quantity::from("0.12345"),
            Price::from("2501.23"),
            Money::from("0.001 ETH"),
            LiquiditySide::Maker,
            Some(cid),
            None,
            UnixNanos::from(1_709_654_401_000_000_000_u64),
            ts_init,
            Some(fill.report_id),
        );
        assert_eq!(fill.as_ref(), &expected);
    }

    #[rstest]
    fn test_execution_report_skips_restored_mass_status_trade() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let state = WsDispatchState::default();
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let account_id = AccountId::from("BINANCE-001");
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let ts_init = clock.get_time_ns();
        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id,
            2,
            5,
            account_id,
            false,
            ts_init,
        )
        .unwrap();
        let fill =
            parse_spot_exec_report_to_fill(&msg, instrument_id, 2, 5, account_id, ts_init).unwrap();
        let orders = indexmap::IndexMap::from([(report.venue_order_id, report)]);
        state.restore_terminal_fills(&orders, &[fill]);
        let seen = state.seen_trade_ids();

        let dispatch = |msg: &BinanceSpotExecutionReport| {
            dispatch_execution_report(
                msg, &emitter, &client, account_id, false, &state, &seen, ts_init,
            );
        };

        dispatch(&msg);
        assert!(rx.try_recv().is_err());
        msg.trade_id += 1;
        dispatch(&msg);
        let status = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::Order(status)) = status else {
            panic!("Expected a genuinely new untracked order status report");
        };

        assert_eq!(status.venue_order_id, VenueOrderId::from("12345678"));
        assert_eq!(status.filled_qty, Quantity::from("1"));
        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
            panic!("Expected a genuinely new untracked fill report");
        };

        assert_eq!(fill.trade_id, TradeId::from("98765433"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_closed_mass_status_retires_restored_order(#[values(false, true)] accepted: bool) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let state = WsDispatchState::default();
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let account_id = AccountId::from("BINANCE-001");
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let ts_init = clock.get_time_ns();
        let report = parse_spot_exec_report_to_order_status(
            &msg,
            instrument_id,
            2,
            5,
            account_id,
            false,
            ts_init,
        )
        .unwrap();
        let fill =
            parse_spot_exec_report_to_fill(&msg, instrument_id, 2, 5, account_id, ts_init).unwrap();
        let cid = report.client_order_id.unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .quantity(report.quantity)
            .price(report.price.unwrap())
            .build();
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

        state.restore_order(&order, None, 2);
        state.restore_terminal_fills(
            &indexmap::IndexMap::from([(report.venue_order_id, report.clone())]),
            std::slice::from_ref(&fill),
        );

        for event in generate_reconciliation_order_pre_fill_events(&order, &report, ts_init) {
            order.apply(event).unwrap();
        }

        let instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());
        order
            .apply(reconcile_fill_report(&order, &fill, &instrument, ts_init, false).unwrap())
            .unwrap();
        dispatch_execution_report(
            &msg,
            &emitter,
            &client,
            account_id,
            false,
            &state,
            &state.seen_trade_ids(),
            ts_init,
        );
        msg.execution_type = BinanceSpotExecutionType::New;
        dispatch_execution_report(
            &msg,
            &emitter,
            &client,
            account_id,
            false,
            &state,
            &state.seen_trade_ids(),
            ts_init,
        );
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("1"));
        assert!(state.is_terminal(&cid));
        assert!(!state.order_identities.contains_key(&cid));
        assert!(!state.has_emitted_accepted(&cid));
        assert!(!state.has_filled(&cid));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_terminal_execution_report_restored_trade_replay() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let cid = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let account_id = AccountId::from("BINANCE-001");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("2"))
            .price(Price::from("2500.00"))
            .build();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("12345678"));
        order.apply(accepted).unwrap();
        let fill = OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .account_id(account_id)
            .venue_order_id(VenueOrderId::from("12345678"))
            .trade_id(TradeId::from("98765432"))
            .last_qty(Quantity::from("1"))
            .last_px(Price::from("2500.00"))
            .build();
        order.apply(OrderEventAny::Filled(fill)).unwrap();
        let state = WsDispatchState::default();
        state.restore_order(&order, None, 2);
        state.cleanup_terminal(cid);
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        dispatch_execution_report(
            &report,
            &emitter,
            &client,
            account_id,
            false,
            &state,
            &state.seen_trade_ids(),
            clock.get_time_ns(),
        );
        assert!(state.is_terminal(&cid));
        assert!(state.seen_trade_ids().lock().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_tracked_execution_report_trade_dedup() {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("x-TD67BGP9-T0000000000000");
        let local_client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let dispatch_state = create_tracked_dispatch_state(
            local_client_order_id,
            InstrumentId::from("ETHUSDT.BINANCE"),
        );
        dispatch_state
            .order_identities
            .get_mut(&local_client_order_id)
            .unwrap()
            .price = Some(Price::from("2500.00"));
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        let trade_json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let report: BinanceSpotExecutionReport = serde_json::from_str(&trade_json).unwrap();

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::ExecutionReport(Box::new(report.clone())),
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );
        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::ExecutionReport(Box::new(report)),
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }

        assert_eq!(events.len(), 2);

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = &events[0] else {
            panic!("Expected acceptance before the first fill")
        };

        let expected = OrderAccepted::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("TEST-STRATEGY"),
            InstrumentId::from("ETHUSDT.BINANCE"),
            local_client_order_id,
            VenueOrderId::from("12345678"),
            AccountId::from("BINANCE-001"),
            accepted.event_id,
            accepted.ts_init,
            accepted.ts_init,
            false,
        );
        assert_eq!(*accepted, expected);

        let fills: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))))
            .collect();
        assert_eq!(fills.len(), 1, "duplicate trade should be deduped");

        match fills[0] {
            ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
                assert_eq!(
                    fill.client_order_id,
                    ClientOrderId::from("O-20200101-000000-000-000-0"),
                );
                assert_eq!(fill.trade_id, TradeId::new("98765432"));
                assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
                assert_eq!(fill.currency, Currency::USDT());
                assert_eq!(fill.last_px, Price::from("2500.00"));
                assert_eq!(fill.last_qty, Quantity::from("1.00000"));
                assert_eq!(
                    fill.commission,
                    Some(Money::from_decimal(Decimal::new(1, 3), Currency::ETH()).unwrap()),
                );
            }
            _ => unreachable!(),
        }
        let _ = client_order_id;
    }

    #[rstest]
    #[case::single(false, false)]
    #[case::multiple_stable(true, false)]
    #[case::multiple_changed(true, true)]
    fn test_dispatch_quote_quantity_market_order(
        #[values(false, true)] new_before_trade: bool,
        #[values(false, true)] http_before_trade: bool,
        #[case] multiple_fills: bool,
        #[case] quantity_changes: bool,
        #[values(false, true)] quote_quantity: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let account_id = AccountId::from("BINANCE-001");
        let venue_order_id = VenueOrderId::from("12345678");
        let base_qty = Quantity::from("0.00300");

        let mut order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("TEST-STRATEGY"))
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(if quote_quantity {
                Quantity::from("13.00000")
            } else {
                base_qty
            })
            .quote_quantity(quote_quantity)
            .build();

        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        {
            let mut identity = state.order_identities.get_mut(&client_order_id).unwrap();
            identity.order_type = OrderType::Market;
            identity.quantity = order.quantity();
            identity.is_quote_quantity = quote_quantity;
        }

        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let mut new: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        new.order_type = "MARKET".to_string();
        new.original_qty = "0.00300000".to_string();
        new.price = "0.00000000".to_string();

        let dispatch = |report: &BinanceSpotExecutionReport| {
            dispatch_execution_report(
                report,
                &emitter,
                &http_client,
                account_id,
                false,
                &state,
                &seen_trade_ids,
                UnixNanos::from(1_709_654_402_000_000_000),
            );
        };

        if http_before_trade {
            handle_spot_order_submit_success(client_order_id, venue_order_id);
        }

        if new_before_trade {
            dispatch(&new);
            dispatch(&new);
        }

        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let mut trade: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        trade.order_type = "MARKET".to_string();
        trade.price = new.price.clone();

        trade.original_qty = if quote_quantity && quantity_changes {
            "0.00400000".to_string()
        } else {
            new.original_qty.clone()
        };

        trade.is_maker = false;
        trade.last_filled_price = "4000.00".to_string();
        trade.last_filled_qty = if multiple_fills {
            "0.00100000"
        } else {
            "0.00300000"
        }
        .to_string();

        trade.cumulative_filled_qty = trade.last_filled_qty.clone();

        trade.order_status = if multiple_fills {
            BinanceOrderStatus::PartiallyFilled
        } else {
            BinanceOrderStatus::Filled
        };

        trade.commission = "0.01200000".to_string();
        trade.commission_asset = Some(Ustr::from("USDT"));
        dispatch(&trade);
        dispatch(&trade);

        if !http_before_trade {
            handle_spot_order_submit_success(client_order_id, venue_order_id);
        }

        if !new_before_trade && multiple_fills {
            dispatch(&new);
        }

        if multiple_fills {
            trade.original_qty = new.original_qty.clone();
            trade.trade_id += 1;
            trade.event_time += 1;
            trade.last_filled_qty = "0.00200000".to_string();
            trade.cumulative_filled_qty = "0.00300000".to_string();
            trade.last_filled_price = "4500.00".to_string();
            trade.commission = "0.00000200".to_string();
            trade.commission_asset = Some(Ustr::from("ETH"));
            trade.order_status = BinanceOrderStatus::Filled;
            dispatch(&trade);
            dispatch(&trade);
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        for event in &events {
            let ExecutionEvent::Order(event) = event else {
                panic!("Expected typed order event, was {event:?}")
            };

            order.apply(event.clone()).unwrap();
            if let OrderEventAny::Filled(fill) = event {
                assert_eq!(
                    order.status(),
                    if multiple_fills && fill.trade_id == TradeId::from("98765432") {
                        OrderStatus::PartiallyFilled
                    } else {
                        OrderStatus::Filled
                    },
                );
            }
        }

        let fills: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(
            events.len(),
            2 + usize::from(quote_quantity)
                + usize::from(multiple_fills)
                + usize::from(quote_quantity && quantity_changes)
        );
        assert!(matches!(
            events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        if quote_quantity {
            let ExecutionEvent::Order(OrderEventAny::Updated(update)) = &events[1] else {
                panic!("Expected quantity update")
            };

            assert_eq!(
                update.quantity,
                if quantity_changes {
                    Quantity::from("0.00400")
                } else {
                    base_qty
                },
            );
            assert!(!update.is_quote_quantity);
            assert_eq!(update.price, None);
            assert_eq!(update.trigger_price, None);
            assert_eq!(update.account_id, Some(account_id));
            assert_eq!(update.venue_order_id, Some(venue_order_id));
        }

        assert_eq!(fills.len(), 1 + usize::from(multiple_fills));
        assert_eq!(
            fills[0].last_qty,
            Quantity::from(if multiple_fills { "0.00100" } else { "0.00300" })
        );
        assert_eq!(fills[0].last_px, Price::from("4000.00"));
        assert_eq!(fills[0].commission, Some(Money::from("0.012 USDT")));
        assert_eq!(fills[0].trade_id, TradeId::from("98765432"));

        if multiple_fills {
            assert_eq!(fills[1].last_qty, Quantity::from("0.00200"));
            assert_eq!(fills[1].last_px, Price::from("4500.00"));
            assert_eq!(fills[1].commission, Some(Money::from("0.000002 ETH")));
            assert_eq!(fills[1].trade_id, TradeId::from("98765433"));
        }

        for fill in fills {
            assert_eq!(fill.client_order_id, client_order_id);
            assert_eq!(fill.venue_order_id, venue_order_id);
            assert_eq!(fill.account_id, account_id);
            assert_eq!(fill.instrument_id, instrument_id);
            assert_eq!(fill.strategy_id, order.strategy_id());
            assert_eq!(fill.trader_id, order.trader_id());
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.order_type, OrderType::Market);
            assert_eq!(fill.currency, Currency::USDT());
            assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
            assert_eq!(fill.position_id, None);
            assert!(!fill.reconciliation);
        }

        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), base_qty);
        assert_eq!(order.filled_qty(), base_qty);
        assert_eq!(order.leaves_qty(), Quantity::zero(5));
        assert!(!order.is_quote_quantity());
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
        assert_eq!(
            order.commissions().get(&Currency::USDT()),
            Some(&Money::from("0.012 USDT"))
        );
        assert_eq!(
            order.commissions().get(&Currency::ETH()),
            multiple_fills.then_some(&Money::from("0.000002 ETH"))
        );
        assert!(state.order_identities.is_empty());

        dispatch(&new);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::malformed("invalid")]
    #[case::zero("0")]
    #[case::below_filled("0.001")]
    fn test_dispatch_quote_quantity_invalid_base_quantity_recovers(#[case] original_qty: &str) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        {
            let mut identity = state.order_identities.get_mut(&client_order_id).unwrap();
            identity.order_type = OrderType::Market;
            identity.is_quote_quantity = true;
            identity.quantity = Quantity::from("13.00000");
        }

        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let mut trade: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        trade.original_qty = original_qty.to_string();
        trade.last_filled_qty = "0.003".to_string();
        trade.cumulative_filled_qty = "0.003".to_string();

        let dispatch = |report: &BinanceSpotExecutionReport| {
            dispatch_execution_report(
                report,
                &emitter,
                &http_client,
                AccountId::from("BINANCE-001"),
                false,
                &state,
                &seen_trade_ids,
                clock.get_time_ns(),
            );
        };

        dispatch(&trade);
        let rejected_events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let tracked_after_error = state.order_identities.contains_key(&client_order_id);
        let consumed_after_error = seen_trade_ids
            .lock()
            .contains(&(trade.symbol, trade.trade_id));
        trade.original_qty = "0.003".to_string();
        dispatch(&trade);
        let recovered_events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

        assert_eq!(rejected_events.len(), 1);
        assert!(matches!(
            rejected_events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(tracked_after_error);
        assert!(!consumed_after_error);
        assert_eq!(recovered_events.len(), 2);
        assert!(
            matches!(&recovered_events[0], ExecutionEvent::Order(OrderEventAny::Updated(event)) if event.quantity == Quantity::from("0.00300") && !event.is_quote_quantity)
        );
        assert!(
            matches!(&recovered_events[1], ExecutionEvent::Order(OrderEventAny::Filled(event)) if event.last_qty == Quantity::from("0.00300"))
        );
        assert!(state.order_identities.is_empty());
    }

    #[rstest]
    #[case::quantity("last_filled_qty", "not-a-number")]
    #[case::commission_malformed("commission", "not-a-number")]
    #[case::commission_out_of_range("commission", "100000000000000000000")]
    fn test_dispatch_tracked_execution_report_invalid_fill_emits_nothing(
        #[case] field: &str,
        #[case] value: &str,
    ) {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let dispatch_state = create_tracked_dispatch_state(
            ClientOrderId::from("O-20200101-000000-000-000-0"),
            InstrumentId::from("ETHUSDT.BINANCE"),
        );
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        let trade_json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_trade.json",
        );
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&trade_json).unwrap();
        match field {
            "last_filled_qty" => report.last_filled_qty = value.to_owned(),
            "commission" => report.commission = value.to_owned(),
            _ => panic!("Unexpected field {field}"),
        }

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::ExecutionReport(Box::new(report)),
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }

        assert!(events.is_empty());
        assert!(
            !dispatch_state
                .has_emitted_accepted(&ClientOrderId::from("O-20200101-000000-000-000-0"),)
        );
    }

    #[rstest]
    fn test_dispatch_execution_report_invalid_client_order_id_emits_nothing() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let dispatch_state = WsDispatchState::default();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        report.client_order_id = "x-TD67BGP9-R".to_string();

        dispatch_execution_report(
            &report,
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );

        assert!(rx.try_recv().is_err());
        assert!(dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    fn test_dispatch_execution_report_canceled_resolves_order_by_orig_client_order_id() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let dispatch_state = WsDispatchState::default();
        dispatch_state.insert_accepted(client_order_id);
        dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("TEST-STRATEGY"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                price: None,
                quantity: Quantity::from("1"),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_canceled.json",
        );
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        report.original_client_order_id = Some(report.client_order_id.clone());
        report.client_order_id = "web_9f8e7d6c5b4a".to_string();

        dispatch_execution_report(
            &report,
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );

        match rx.try_recv().expect("OrderCanceled expected") {
            ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
            }
            other => panic!("Expected OrderCanceled, was {other:?}"),
        }
        assert!(rx.try_recv().is_err());
        assert!(dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    fn test_build_cancel_replace_params_sends_cancel_new_client_order_id() {
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("2500.00"))
            .build();
        let cmd = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            None,
            StrategyId::from("TEST-STRATEGY"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("12345678")),
            Some(Quantity::from("2")),
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        let cancel_id = cancel_replace_cancel_id();

        let params = build_cancel_replace_params(
            &cmd,
            &order,
            Quantity::from("2"),
            false,
            cancel_id.clone(),
        )
        .unwrap();

        assert!(cancel_id.len() <= 36);
        assert_eq!(params.cancel_order_id, Some(12_345_678));
        assert_eq!(
            params.cancel_new_client_order_id.as_deref(),
            Some(cancel_id.as_str())
        );
        let json = serde_json::to_value(&params).unwrap();
        assert_eq!(json["cancelNewClientOrderId"], cancel_id);
    }

    #[rstest]
    fn test_dispatch_execution_report_cancel_replace_skips_cancel_then_updates_on_new() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let dispatch_state = WsDispatchState::default();
        dispatch_state.insert_accepted(client_order_id);
        dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("TEST-STRATEGY"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                price: None,
                quantity: Quantity::from("1"),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let account_id = AccountId::from("BINANCE-001");

        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_canceled.json",
        );
        let mut canceled: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        canceled.original_client_order_id = Some(canceled.client_order_id.clone());
        let cancel_id = cancel_replace_cancel_id();
        dispatch_state.insert_cancel_replace(cancel_id.clone());
        canceled.client_order_id = cancel_id;

        dispatch_execution_report(
            &canceled,
            &emitter,
            &http_client,
            account_id,
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );

        assert!(rx.try_recv().is_err(), "cancel half must not emit");
        assert!(
            dispatch_state
                .order_identities
                .contains_key(&client_order_id)
        );

        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let mut new: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        new.order_id = canceled.order_id + 1;

        dispatch_execution_report(
            &new,
            &emitter,
            &http_client,
            account_id,
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );

        match rx.try_recv().expect("OrderUpdated expected") {
            ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::new(new.order_id.to_string()))
                );
            }
            other => panic!("Expected OrderUpdated, was {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    fn cancel_replace_cancel_report(cancel_id: &str) -> BinanceSpotExecutionReport {
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_canceled.json",
        );
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        report.original_client_order_id = Some(report.client_order_id.clone());
        report.client_order_id = cancel_id.to_string();
        report
    }

    fn reject_cancel_replace(
        request_id: &str,
        code: i32,
        emitter: &ExecutionEventEmitter,
        http_client: &BinanceSpotHttpClient,
        dispatch_state: &WsDispatchState,
        task_spawner: &TaskSpawner,
        clock: &'static AtomicTime,
    ) {
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::CancelReplaceRejected {
                request_id: request_id.to_string(),
                status: 400,
                code,
                msg: "Order cancel-replace partially failed".to_string(),
            },
            emitter,
            http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            task_spawner,
        );
    }

    #[rstest]
    #[case::cancel_report_first(true)]
    #[case::rejection_first(false)]
    fn test_cancel_replace_rejected_after_confirmed_cancel_emits_canceled(
        #[case] cancel_report_first: bool,
    ) {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let dispatch_state = create_tracked_dispatch_state(client_order_id, instrument_id);
        dispatch_state.insert_accepted(client_order_id);
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let account_id = AccountId::from("BINANCE-001");

        let cancel_id = cancel_replace_cancel_id();
        dispatch_state.insert_cancel_replace(cancel_id.clone());
        dispatch_state.pending_requests.insert(
            "req-modify".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id,
                venue_order_id: Some(VenueOrderId::from("12345678")),
                operation: PendingOperation::Modify,
            },
        );
        dispatch_state
            .cancel_replace_request_ids
            .insert("req-modify".to_string(), cancel_id.clone());
        dispatch_state.begin_replace(client_order_id, VenueOrderId::from("12345678"));
        let canceled = cancel_replace_cancel_report(&cancel_id);

        if cancel_report_first {
            dispatch_execution_report(
                &canceled,
                &emitter,
                &http_client,
                account_id,
                false,
                &dispatch_state,
                &seen_trade_ids,
                clock.get_time_ns(),
            );
            assert!(rx.try_recv().is_err(), "cancel report must be withheld");
        }

        reject_cancel_replace(
            "req-modify",
            -2021,
            &emitter,
            &http_client,
            &dispatch_state,
            &task_spawner,
            clock,
        );

        match rx.try_recv().expect("OrderModifyRejected expected") {
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
            }
            other => panic!("Expected OrderModifyRejected, was {other:?}"),
        }

        if !cancel_report_first {
            assert!(rx.try_recv().is_err(), "no cancel confirmed yet");
            dispatch_execution_report(
                &canceled,
                &emitter,
                &http_client,
                account_id,
                false,
                &dispatch_state,
                &seen_trade_ids,
                clock.get_time_ns(),
            );
        }

        match rx.try_recv().expect("OrderCanceled expected") {
            ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.venue_order_id, Some(VenueOrderId::from("12345678")));
                assert_eq!(
                    event.ts_event,
                    UnixNanos::from(1_709_654_402_000_000_000_u64)
                );
            }
            other => panic!("Expected OrderCanceled, was {other:?}"),
        }
        assert!(rx.try_recv().is_err());
        assert!(dispatch_state.order_identities.is_empty());
        assert!(dispatch_state.pending_requests.is_empty());
        assert!(dispatch_state.cancel_replace_request_ids.is_empty());
    }

    #[rstest]
    #[case::partial_failure(-2021, 409, true)]
    #[case::ambiguous(BINANCE_STATUS_UNKNOWN_CODE, 500, false)]
    fn test_http_modify_failure_replays_withheld_cancel_without_identity(
        #[case] code: i64,
        #[case] status: u16,
        #[case] definitive: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let dispatch_state = WsDispatchState::default();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let account_id = AccountId::from("BINANCE-001");
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");

        let cancel_id = cancel_replace_cancel_id();
        dispatch_state.insert_cancel_replace(cancel_id.clone());
        let canceled = cancel_replace_cancel_report(&cancel_id);

        dispatch_execution_report(
            &canceled,
            &emitter,
            &http_client,
            account_id,
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );
        assert!(rx.try_recv().is_err(), "cancel report must be withheld");

        let command = ModifyOrder::new(
            TraderId::from("TESTER-001"),
            None,
            StrategyId::from("TEST-STRATEGY"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("12345678")),
            Some(Quantity::from("2")),
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        let error = anyhow::anyhow!(BinanceSpotHttpError::BinanceError {
            code,
            message: "Order cancel-replace partially failed.".to_string(),
            status,
            retry_after: None,
        });

        handle_http_modify_failure(
            &error,
            &command,
            &cancel_id,
            &emitter,
            &dispatch_state,
            account_id,
            clock.get_time_ns(),
        );

        if !definitive {
            assert!(
                rx.try_recv().is_err(),
                "ambiguous outcome must remain pending"
            );
            return;
        }

        match rx.try_recv().expect("OrderModifyRejected expected") {
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
            }
            other => panic!("Expected OrderModifyRejected, was {other:?}"),
        }

        match rx.try_recv().expect("cancel status report expected") {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                assert_eq!(report.client_order_id, Some(client_order_id));
                assert_eq!(report.venue_order_id, VenueOrderId::from("12345678"));
                assert_eq!(report.order_status, OrderStatus::Canceled);
                assert_eq!(
                    report.ts_last,
                    UnixNanos::from(1_709_654_402_000_000_000_u64)
                );
            }
            other => panic!("Expected order status report, was {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::unexpected_response(BINANCE_UNEXPECTED_RESPONSE_CODE)]
    #[case::status_unknown(BINANCE_STATUS_UNKNOWN_CODE)]
    fn test_cancel_replace_ambiguous_rejection_keeps_withholding_cancel(#[case] code: i64) {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let dispatch_state = create_tracked_dispatch_state(client_order_id, instrument_id);
        dispatch_state.insert_accepted(client_order_id);
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let account_id = AccountId::from("BINANCE-001");

        let cancel_id = cancel_replace_cancel_id();
        dispatch_state.insert_cancel_replace(cancel_id.clone());
        dispatch_state.pending_requests.insert(
            "req-modify".to_string(),
            PendingRequest {
                command_id: None,
                client_order_id,
                venue_order_id: Some(VenueOrderId::from("12345678")),
                operation: PendingOperation::Modify,
            },
        );
        dispatch_state
            .cancel_replace_request_ids
            .insert("req-modify".to_string(), cancel_id.clone());
        dispatch_state.begin_replace(client_order_id, VenueOrderId::from("12345678"));
        let canceled = cancel_replace_cancel_report(&cancel_id);

        dispatch_execution_report(
            &canceled,
            &emitter,
            &http_client,
            account_id,
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );
        reject_cancel_replace(
            "req-modify",
            i32::try_from(code).unwrap(),
            &emitter,
            &http_client,
            &dispatch_state,
            &task_spawner,
            clock,
        );

        assert!(
            rx.try_recv().is_err(),
            "ambiguous outcome must remain pending"
        );

        // The replacement did go through: its NEW still drives OrderUpdated
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let mut new: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        new.order_id = canceled.order_id + 1;

        dispatch_execution_report(
            &new,
            &emitter,
            &http_client,
            account_id,
            false,
            &dispatch_state,
            &seen_trade_ids,
            clock.get_time_ns(),
        );

        match rx.try_recv().expect("OrderUpdated expected") {
            ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::new(new.order_id.to_string()))
                );
            }
            other => panic!("Expected OrderUpdated, was {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::as_expired(false, OrderStatus::Expired)]
    #[case::as_canceled(true, OrderStatus::Canceled)]
    fn test_normalize_spot_order_status_report_expired_respects_config(
        #[case] treat_expired_as_canceled: bool,
        #[case] expected: OrderStatus,
    ) {
        let clock = get_atomic_clock_realtime();
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_expired.json",
        );
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let mut report = parse_spot_exec_report_to_order_status(
            &msg,
            InstrumentId::from("ETHUSDT.BINANCE"),
            2,
            5,
            AccountId::from("BINANCE-001"),
            false,
            clock.get_time_ns(),
        )
        .unwrap();
        let mut reports = vec![report.clone()];

        normalize_spot_order_status_report(&mut report, treat_expired_as_canceled);
        normalize_spot_order_status_reports(&mut reports, treat_expired_as_canceled);

        assert_eq!(report.order_status, expected);
        assert_eq!(reports[0].order_status, expected);
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::external(false)]
    fn test_cancel_identifier_preserves_external_orders(#[case] tracked: bool) {
        let client_order_id = ClientOrderId::from("cancel-target");
        let cmd = CancelOrder::new(
            TraderId::from("TESTER-001"),
            None,
            StrategyId::from("TEST-STRATEGY"),
            InstrumentId::from("ETHUSDT.BINANCE"),
            client_order_id,
            Some(VenueOrderId::from("12345")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let params = build_cancel_order_params(&cmd, tracked);

        assert_eq!(params.symbol, "ETHUSDT");
        assert_eq!(params.order_id, (!tracked).then_some(12345));
        assert_eq!(
            params.orig_client_order_id,
            tracked.then(|| encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID))
        );
        assert_eq!(params.new_client_order_id, None);
    }

    #[rstest]
    #[case::stream_first(false, false)]
    #[case::http_first(true, false)]
    #[case::replacement_rejected(false, true)]
    fn test_cancel_replace_preserves_logical_order(
        #[case] http_first: bool,
        #[case] rejected: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let state =
            create_tracked_dispatch_state(client_order_id, InstrumentId::from("ETHUSDT.BINANCE"));
        let seen = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let mut original: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        original.client_order_id =
            encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);
        let dispatch = |report: &BinanceSpotExecutionReport| {
            dispatch_execution_report(
                report,
                &emitter,
                &client,
                AccountId::from("BINANCE-001"),
                false,
                &state,
                &seen,
                clock.get_time_ns(),
            );
        };
        dispatch(&original);
        let old_id = VenueOrderId::from(original.order_id.to_string());
        let new_id = VenueOrderId::from((original.order_id + 1).to_string());
        state.begin_replace(client_order_id, old_id);
        let mut replacement = original.clone();
        replacement.order_id += 1;
        replacement.price = "2501.00".to_string();
        replacement.original_qty = "2.00000".to_string();

        if http_first {
            assert_eq!(
                state.record_order_update(
                    client_order_id,
                    new_id,
                    Quantity::from("2.00000"),
                    Price::from("2501.00"),
                    None
                ),
                Some(true)
            );
        }
        let mut canceled = original.clone();
        canceled.execution_type = BinanceSpotExecutionType::Canceled;
        canceled.original_client_order_id = Some(original.client_order_id);
        canceled.client_order_id = "venue-cancel-request".to_string();
        dispatch(&canceled);

        if rejected {
            let event = state
                .reject_replace(client_order_id)
                .expect("Cancellation must be retained");
            assert_eq!(event.venue_order_id, Some(old_id));
            state.cleanup_terminal(client_order_id);
            emitter.send_order_event(OrderEventAny::Canceled(event));
        } else {
            dispatch(&replacement);
            dispatch(&replacement);
            dispatch(&canceled);
            assert!(state.order_identities.contains_key(&client_order_id));
            assert_eq!(
                state.record_order_update(
                    client_order_id,
                    new_id,
                    Quantity::from("2.00000"),
                    Price::from("2501.00"),
                    None
                ),
                Some(false)
            );
        }
        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        if rejected {
            assert!(matches!(
                rx.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Canceled(_))
            ));
        } else if !http_first {
            let ExecutionEvent::Order(OrderEventAny::Updated(event)) = rx.try_recv().unwrap()
            else {
                panic!("Expected replacement update");
            };
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(new_id));
            assert_eq!(event.quantity, Quantity::from("2.00000"));
            assert_eq!(event.price, Some(Price::from("2501.00")));
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::duplicate("duplicate")]
    #[case::quantity("quantity")]
    #[case::price("price")]
    #[case::trigger("trigger")]
    #[case::replacement("replacement")]
    fn test_dispatch_new_emits_only_changed_order_terms(#[case] change: &str) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let state = create_tracked_dispatch_state(client_order_id, instrument_id);
        let identity = state
            .order_identities
            .get(&client_order_id)
            .unwrap()
            .clone();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_new.json",
        );
        let mut report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        let dispatch = |report: &BinanceSpotExecutionReport| {
            dispatch_tracked_execution_report(
                report,
                &emitter,
                AccountId::from("BINANCE-001"),
                false,
                &state,
                &seen_trade_ids,
                client_order_id,
                &identity,
                instrument_id,
                2,
                5,
                Currency::USDT(),
                clock.get_time_ns(),
            );
        };
        dispatch(&report);
        match change {
            "quantity" => report.original_qty = "2.00000".to_string(),
            "price" => report.price = "2501.00".to_string(),
            "trigger" => report.stop_price = "2499.00".to_string(),
            "replacement" => report.order_id += 1,
            "duplicate" => {}
            _ => unreachable!(),
        }
        dispatch(&report);
        dispatch(&report);

        assert!(matches!(
            rx.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        if change != "duplicate" {
            let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = rx.try_recv().unwrap()
            else {
                panic!("expected changed order update");
            };
            assert_eq!(updated.client_order_id, client_order_id);
            assert_eq!(
                updated.venue_order_id,
                Some(VenueOrderId::from(report.order_id.to_string()))
            );
            assert_eq!(
                updated.quantity,
                Quantity::from(report.original_qty.as_str())
            );
            assert_eq!(updated.price, Some(Price::from(report.price.as_str())));
            assert_eq!(
                updated.trigger_price,
                (change == "trigger").then(|| Price::from("2499.00"))
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::as_expired(false)]
    #[case::as_canceled(true)]
    fn test_dispatch_tracked_execution_report_expired_respects_config(
        #[case] treat_expired_as_canceled: bool,
    ) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-0");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let dispatch_state = WsDispatchState::default();
        dispatch_state.insert_accepted(client_order_id);
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));
        let identity = OrderIdentity {
            instrument_id,
            strategy_id: StrategyId::from("TEST-STRATEGY"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            price: None,
            quantity: Quantity::from("1"),
            is_quote_quantity: false,
            venue_position_id: None,
        };

        let json = crate::common::testing::load_fixture_string(
            "spot/user_data_json/execution_report_expired.json",
        );
        let report: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();

        dispatch_tracked_execution_report(
            &report,
            &emitter,
            AccountId::from("BINANCE-001"),
            treat_expired_as_canceled,
            &dispatch_state,
            &seen_trade_ids,
            client_order_id,
            &identity,
            instrument_id,
            2,
            5,
            Currency::USDT(),
            clock.get_time_ns(),
        );

        let event = rx.try_recv().expect("terminal order event expected");
        match (treat_expired_as_canceled, event) {
            (true, ExecutionEvent::Order(OrderEventAny::Canceled(event))) => {
                assert_eq!(event.client_order_id, client_order_id);
            }
            (false, ExecutionEvent::Order(OrderEventAny::Expired(event))) => {
                assert_eq!(event.client_order_id, client_order_id);
            }
            (_, other) => panic!("Expected terminal expired/canceled event, was {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dispatch_tracked_execution_report_rejected_gtx_sets_post_only() {
        let tasks = TaskGroup::new();
        let task_spawner = tasks.spawner().expect("task spawner");
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = create_test_emitter(clock);
        let http_client = create_test_http_client(clock);
        let client_order_id = ClientOrderId::from("O-20200101-000000-000-000-1");
        let dispatch_state =
            create_tracked_dispatch_state(client_order_id, InstrumentId::from("ETHUSDT.BINANCE"));
        let ws_authenticated = tokio::sync::Notify::new();
        let ws_user_data_subscribed = tokio::sync::Notify::new();
        let (ws_setup_error_tx, _ws_setup_error_rx) = tokio::sync::mpsc::unbounded_channel();
        let seen_trade_ids = Arc::new(Mutex::new(FifoCache::new()));

        let encoded = encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);
        let report_json = format!(
            r#"{{
                "e":"executionReport","E":1709654400000,"s":"ETHUSDT",
                "c":"{encoded}","S":"BUY","o":"LIMIT","f":"GTX",
                "q":"1.00000000","p":"2500.00000000","P":"0.00000000",
                "x":"REJECTED","X":"REJECTED","r":"NONE","i":12345678,
                "l":"0.00000000","z":"0.00000000","L":"0.00000000",
                "n":"0","N":null,"T":1709654400000,"t":-1,"w":false,"m":false,
                "O":1709654400000,"Z":"0.00000000","C":""
            }}"#,
        );
        let report: BinanceSpotExecutionReport = serde_json::from_str(&report_json).unwrap();

        dispatch_ws_trading_message(
            BinanceSpotWsTradingMessage::ExecutionReport(Box::new(report)),
            &emitter,
            &http_client,
            AccountId::from("BINANCE-001"),
            false,
            clock,
            &dispatch_state,
            &ws_authenticated,
            &ws_user_data_subscribed,
            &ws_setup_error_tx,
            &seen_trade_ids,
            &task_spawner,
        );

        match rx.try_recv().expect("OrderRejected event expected") {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.account_id, AccountId::from("BINANCE-001"));
                assert!(event.due_post_only);
            }
            other => panic!("Expected OrderRejected event, was {other:?}"),
        }
    }

    fn test_execution_client(
        base_url_http: String,
    ) -> (BinanceSpotExecutionClient, Rc<RefCell<Cache>>) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *BINANCE_CLIENT_ID,
            *BINANCE_VENUE,
            OmsType::Hedging,
            AccountId::from("BINANCE-001"),
            AccountType::Cash,
            None,
            cache.clone(),
        );
        let config = BinanceExecutionClientConfig {
            base_url_http: Some(base_url_http),
            use_ws_trading: false,
            api_key: Some("test_api_key".into()),
            api_secret: Some("test_api_secret".into()),
            ..Default::default()
        };

        (
            BinanceSpotExecutionClient::new(core, config).unwrap(),
            cache,
        )
    }

    async fn wait_for_spawned_tasks(client: &BinanceSpotExecutionClient) {
        for _ in 0..40 {
            if client.pending_tasks.all_finished() {
                return;
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        panic!("timed out waiting for spawned Binance Spot execution tasks");
    }

    #[rstest]
    #[case::tracked_target(true, true, "BTCUSDT", 20, 1929, "21")]
    #[case::untracked_target(false, true, "BTCUSDT", 20, 1929, "21")]
    #[case::untracked_sibling(true, false, "BTCUSDT", 20, 1929, "21")]
    #[case::wrong_order_in_status_report(true, false, "BTCUSDT", 29, 1929, "21")]
    #[case::wrong_symbol_in_status_report(true, false, "ETHUSDT", 20, 1929, "21")]
    #[case::wrong_list_in_status_report(true, false, "BTCUSDT", 20, 1928, "21")]
    #[case::conflicting_untracked_target(false, true, "BTCUSDT", 20, 1929, "20")]
    #[tokio::test]
    async fn test_http_cancel_list_child_dispatches_both_cancellations(
        #[case] tracked_target: bool,
        #[case] tracked_sibling: bool,
        #[case] status_symbol: &'static str,
        #[case] status_order_id: i64,
        #[case] status_list_id: i64,
        #[case] cancel_venue_id: &str,
    ) {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let first = ClientOrderId::from("first-child");
        let second = ClientOrderId::from("second-child");
        let strategy_id = StrategyId::from("TEST-STRATEGY");
        let identity_conflicts = cancel_venue_id != "21";
        let fixture =
            include_str!("../../test_data/spot/http_json/cancel_open_orders_response.json");
        let responses: Vec<serde_json::Value> = serde_json::from_str(fixture).unwrap();
        let mut response = responses[2].clone();

        for (index, client_id) in [first, second].iter().enumerate() {
            let wire_id = encode_broker_id(client_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);
            response["orders"][index]["clientOrderId"] = serde_json::json!(wire_id);
            response["orderReports"][index]["origClientOrderId"] = serde_json::json!(wire_id);
        }

        let mut status: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/spot/http_json/order_response.json"
        ))
        .unwrap();
        status["symbol"] = serde_json::json!(status_symbol);
        status["orderId"] = serde_json::json!(status_order_id);
        status["orderListId"] = serde_json::json!(status_list_id);
        status["clientOrderId"] = serde_json::json!("binance-generated-cancel-id");
        status["status"] = serde_json::json!("CANCELED");
        let status_requests = Arc::new(AtomicUsize::new(0));
        let hits = status_requests.clone();

        let app = axum::Router::new().route(
            "/api/v3/order",
            axum::routing::delete(move || async move { axum::Json(response) }).get(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(query["symbol"], "BTCUSDT");

                    if !identity_conflicts {
                        assert_eq!(query["orderId"], "20");
                    }

                    axum::Json(status)
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut client, _) = test_execution_client(url.clone());
        client.http_client = BinanceSpotHttpClient::new_with_json_responses(
            BinanceEnvironment::Live,
            get_atomic_clock_realtime(),
            Some("key".into()),
            Some("secret".into()),
            Some(url),
            None,
            None,
            None,
            true,
        )
        .unwrap();
        client
            .http_client
            .cache_instrument(nautilus_model::instruments::stubs::currency_pair_btcusdt().into());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        for client_order_id in [
            tracked_sibling.then_some(first),
            tracked_target.then_some(second),
        ]
        .into_iter()
        .flatten()
        {
            client.dispatch_state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    instrument_id,
                    strategy_id,
                    order_side: OrderSide::Sell,
                    order_type: OrderType::Limit,
                    price: None,
                    quantity: Quantity::from("1"),
                    is_quote_quantity: false,
                    venue_position_id: None,
                },
            );
        }

        client
            .cancel_order(CancelOrder::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                strategy_id,
                instrument_id,
                second,
                Some(VenueOrderId::from(cancel_venue_id)),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;
        server.abort();

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

        if identity_conflicts {
            assert!(events.is_empty(), "Unexpected events: {events:?}");
            assert_eq!(status_requests.load(Ordering::Relaxed), 0);
            assert!(!client.dispatch_state.is_terminal(&first));
            assert!(!client.dispatch_state.is_terminal(&second));
            return;
        }

        let canceled: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(event)) => Some((
                    event.client_order_id,
                    event.venue_order_id,
                    event.strategy_id,
                )),
                _ => None,
            })
            .collect();

        let mut expected = vec![(second, Some(VenueOrderId::from("21")), strategy_id)];
        if tracked_sibling {
            expected.insert(0, (first, Some(VenueOrderId::from("20")), strategy_id));
        }

        assert_eq!(canceled, expected);
        assert_eq!(
            status_requests.load(Ordering::Relaxed),
            usize::from(!tracked_sibling)
        );

        let reports: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Report(ExecutionReport::Order(report)) => Some((
                    report.client_order_id,
                    report.venue_order_id,
                    report.instrument_id,
                    report.order_status,
                    report.quantity,
                    report.filled_qty,
                )),
                _ => None,
            })
            .collect();

        if !tracked_sibling
            && status_symbol == "BTCUSDT"
            && status_order_id == 20
            && status_list_id == 1929
        {
            assert_eq!(
                reports,
                [(
                    Some(first),
                    VenueOrderId::from("20"),
                    instrument_id,
                    OrderStatus::Canceled,
                    Quantity::from("1.0"),
                    Quantity::from("0.0")
                )]
            );
        } else {
            assert!(reports.is_empty());
        }
    }

    struct MockVenueHits {
        single_cancel: Arc<AtomicUsize>,
        batch: Arc<AtomicUsize>,
        cancel_all: Arc<AtomicUsize>,
    }

    async fn start_cancel_reject_server() -> (String, MockVenueHits) {
        let single_hits = Arc::new(AtomicUsize::new(0));
        let single_hits_clone = single_hits.clone();
        let batch_hits = Arc::new(AtomicUsize::new(0));
        let batch_hits_clone = batch_hits.clone();
        let cancel_all_hits = Arc::new(AtomicUsize::new(0));
        let cancel_all_hits_clone = cancel_all_hits.clone();
        let app = axum::Router::new()
            .route(
                "/api/v3/order",
                axum::routing::delete(move || {
                    let hits = single_hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);

                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(
                                serde_json::json!({"code": -2011, "msg": "Unknown order sent"}),
                            ),
                        )
                    }
                }),
            )
            .route(
                "/api/v3/batchOrders",
                axum::routing::delete(move || {
                    let hits = batch_hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);

                        axum::Json(serde_json::json!([]))
                    }
                }),
            )
            .route(
                "/api/v3/openOrders",
                axum::routing::delete(move || {
                    let hits = cancel_all_hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);

                        axum::Json(serde_json::json!([]))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });

        (
            format!("http://{addr}"),
            MockVenueHits {
                single_cancel: single_hits,
                batch: batch_hits,
                cancel_all: cancel_all_hits,
            },
        )
    }

    #[rstest]
    #[case::buy(Some(OrderSide::Buy), vec![0, 2])]
    #[case::sell(Some(OrderSide::Sell), vec![1, 3])]
    #[tokio::test]
    async fn test_cancel_all_orders_filters_by_side_and_preserves_owners(
        #[case] order_side: Option<OrderSide>,
        #[case] expected_indices: Vec<usize>,
    ) {
        let (base_url, hits) = start_cancel_reject_server().await;
        let (mut client, cache) = test_execution_client(base_url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let other_instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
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
            let venue_order_id = VenueOrderId::from(format!("{}", 1000 + index));
            let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
            cache
                .borrow_mut()
                .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
                .unwrap();
            let order = cache.borrow_mut().update_order(&accepted).unwrap();

            if !open {
                let canceled =
                    TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
                cache.borrow_mut().update_order(&canceled).unwrap();
            }

            orders.push(order);
        }

        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                order_side,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        // Rejections expose per-order ownership in the outcomes
        assert_eq!(hits.single_cancel.load(Ordering::Relaxed), 2);
        assert_eq!(hits.batch.load(Ordering::Relaxed), 0);
        assert_eq!(hits.cancel_all.load(Ordering::Relaxed), 0);

        let mut actual = Vec::new();

        for _ in &expected_indices {
            let event = rx.try_recv().expect("expected OrderCancelRejected event");
            match event {
                ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                    actual.push((rejected.client_order_id, rejected.strategy_id));
                }
                event => panic!("expected OrderCancelRejected, was {event:?}"),
            }
        }

        let mut expected: Vec<_> = expected_indices
            .iter()
            .map(|&index| {
                let order = &orders[index];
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
        let (base_url, hits) = start_cancel_reject_server().await;
        let (mut client, _cache) = test_execution_client(base_url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from("S-001"),
                InstrumentId::from("BTCUSDT.BINANCE"),
                Some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_eq!(hits.single_cancel.load(Ordering::Relaxed), 0);
        assert_eq!(hits.batch.load(Ordering::Relaxed), 0);
        assert_eq!(hits.cancel_all.load(Ordering::Relaxed), 0);
        assert!(rx.try_recv().is_err());
        assert!(client.dispatch_state.pending_requests.is_empty());
    }
}
