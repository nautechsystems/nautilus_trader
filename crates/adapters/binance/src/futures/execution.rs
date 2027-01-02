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

//! Live execution client implementation for the Binance Futures adapter.

use std::{
    cell::Cell,
    future::Future,
    iter,
    ops::RangeInclusive,
    rc::Rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use dashmap::DashMap;
use futures_util::{StreamExt, stream};
use indexmap::{IndexMap, map::Entry};
use nautilus_common::{
    cache::{Cache, OrderRef},
    clients::{ExecutionClient, ExecutionReportTask},
    enums::LogLevel,
    live::runner::get_exec_event_sender,
    messages::execution::{
        BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
        GenerateFillReportsBuilder, GenerateOrderStatusReport, GenerateOrderStatusReports,
        GeneratePositionStatusReports, GeneratePositionStatusReportsBuilder, ModifyOrder,
        PARAMS_CLOSE_POSITION, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
    },
    msgbus::{InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    AtomicSet, DurationNanos, Params, UUID4, UnixNanos,
    datetime::{NANOSECONDS_IN_MILLISECOND, NANOSECONDS_IN_SECOND},
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControlFactory,
    execution::failure::CommandFailure,
    task::{TaskGroup, TaskGroupGuard, TaskJoinOutcome, TaskShutdownError, TaskSlot, finish_task},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{
        AccountType, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce,
        TrailingOffsetType, TriggerType,
    },
    events::{
        AccountState, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDeniedReason,
        OrderEventAny, OrderModifyDenied, OrderModifyRejected, OrderRejected, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, TRIGGERABLE_ORDER_TYPES},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Quantity},
};
use parking_lot::{Mutex, RwLock};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    http::{
        BinanceFuturesHttpError,
        client::{
            BinanceFuturesAlgoOrderQueryResult, BinanceFuturesHttpClient, BinanceFuturesInstrument,
            is_algo_order_type,
        },
        models::{
            BatchOrderResult, BinanceFuturesAlgoOrder, BinanceFuturesFillCommissionError,
            BinanceFuturesOrder, BinancePositionRisk, BinanceUserTrade,
            parse_futures_fill_commission,
        },
        query::{
            BatchCancelItem, BinanceAllOrdersParamsBuilder, BinanceOpenOrdersParams,
            BinanceOrderQueryParams, BinanceOrderQueryParamsBuilder,
            BinancePositionRiskParamsBuilder, BinanceSetLeverageParams, BinanceSetMarginTypeParams,
            BinanceUserTradesParams,
        },
    },
    websocket::{
        streams::{
            client::BinanceFuturesWebSocketClient,
            dispatch::{
                DispatchCtx, dispatch_user_stream_message, make_venue_position_id,
                run_user_stream_dispatch, with_venue_position_id,
            },
            recovery::{
                RecoveryCtx, WsBuildParams, build_and_connect_user_stream, run_recovery_driver,
            },
        },
        trading::{
            client::BinanceFuturesWsTradingClient,
            dispatch::{PendingModify, dispatch_ws_trading_message},
        },
    },
};
use crate::{
    common::{
        consts::{
            BINANCE_FUTURES_DUAL_SIDE_SYNC_REJECT_CODE, BINANCE_FUTURES_USD_WS_API_TESTNET_URL,
            BINANCE_FUTURES_USD_WS_API_URL, BINANCE_GTX_ORDER_REJECT_CODE,
            BINANCE_NAUTILUS_FUTURES_BROKER_ID, BINANCE_NO_SUCH_ORDER_CODE, BINANCE_VENUE,
            BINANCE_WS_HEARTBEAT_SECS,
        },
        credential::resolve_execution_credentials,
        dispatch::{
            CancelTarget, OrderIdentity, PendingOperation, PendingRequest, WsDispatchState,
        },
        encoder::{decode_client_order_id, encode_broker_id, legacy_client_order_id},
        enums::{
            BinanceAlgoStatus, BinanceEnvironment, BinanceFuturesOrderType, BinancePositionSide,
            BinancePriceMatch, BinanceProductType, BinanceSide, BinanceTimeInForce,
            BinanceWorkingType,
        },
        execution::order_to_modify,
        failure::{classify_futures_batch_failure, classify_futures_http_failure, sanitize_reason},
        instruments::{BinanceInstrumentSelector, CONTRACT_TYPE_INFO_KEY, filter_values},
        symbol::{format_binance_symbol, format_instrument_id},
        urls::{get_usdm_ws_route_base_url, get_ws_private_base_url},
    },
    config::BinanceExecutionClientConfig,
    futures::{
        conversions::{
            determine_position_side, normalize_futures_asset, reduce_only_param,
            trailing_offset_to_callback_rate, trailing_offset_to_callback_rate_string,
            with_reduce_only_limit,
        },
        http::{
            client::order_type_to_binance_futures,
            models::BinanceFuturesAccountInfo,
            query::{
                BatchOrderItem, BinanceCancelOrderParamsBuilder, BinanceModifyOrderParams,
                BinanceNewOrderParams,
            },
        },
    },
};

/// Listen key keepalive interval (30 minutes).
const LISTEN_KEY_KEEPALIVE_SECS: u64 = 30 * 60;

/// Consecutive keepalive failures before a listenKey rotation is triggered.
const MAX_KEEPALIVE_FAILURES: u32 = 1;

const USER_TRADES_MAX_INTERVAL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

const USER_TRADES_PAGE_LIMIT: u32 = 1_000;

const MAX_CONCURRENT_FILL_ORDER_LOOKUPS: usize = 4;

// Binance does not define whether its three-month retention is calendar-based or fixed-duration
// An 88-day interval leaves at least one day inside either interpretation
// https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/change-log
const USER_TRADES_COMPLETE_INTERVAL: DurationNanos = DurationNanos::from_days(88);

// Keep half the one-day retention safety margin when a command waits before execution
const USER_TRADES_MAX_TS_INIT_AGE: DurationNanos = DurationNanos::from_hours(12);

const BINANCE_GTD_MIN_LEAD_SECS: u64 = 600;

const BINANCE_GTD_MAX_MILLIS: u64 = 253_402_300_799_000;

/// Query parameter declaring that the command's venue order ID is a Binance Algo Service
/// `algoId`, rather than a regular matching-engine `orderId` or triggered `actualOrderId`.
pub const BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM: &str = "venue_order_id_is_algo_id";

/// Live execution client for Binance Futures trading.
///
/// Implements the [`ExecutionClient`] trait for order management on Binance
/// USD-M and COIN-M Futures markets. Uses HTTP API for order operations and
/// WebSocket for real-time order updates via user data stream.
///
/// Uses a two-tier architecture with an execution handler that maintains
/// pending order maps for correlating WebSocket updates with order context.
#[derive(Debug)]
pub struct BinanceFuturesExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: Arc<BinanceExecutionClientConfig>,
    emitter: ExecutionEventEmitter,
    dispatch_state: Arc<WsDispatchState>,
    position_check_id: Rc<Cell<Option<UUID4>>>,
    pending_modifies: Arc<DashMap<String, PendingModify>>,
    product_type: BinanceProductType,
    http_client: BinanceFuturesHttpClient,
    ws_client: Arc<Mutex<Option<BinanceFuturesWebSocketClient>>>,
    socket_factory: SocketControlFactory,
    ws_trading_client: Option<BinanceFuturesWsTradingClient>,
    instrument_subscription: Option<InstrumentSubscription>,
    listen_key: Arc<RwLock<Option<SecretString>>>,
    recovery_listen_key: Arc<RwLock<Option<SecretString>>>,
    cancellation_token: CancellationToken,
    triggered_algo_order_ids: Arc<AtomicSet<ClientOrderId>>,
    ws_task: Arc<tokio::sync::Mutex<TaskSlot<()>>>,
    dispatch_ctx: Weak<DispatchCtx>,
    recovery_lock: Arc<tokio::sync::Mutex<()>>,
    recovery_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    is_hedge_mode: AtomicBool,
    shutdown_errors: Vec<String>,
}

impl BinanceFuturesExecutionClient {
    /// Creates a new [`BinanceFuturesExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client fails to initialize, credentials are
    /// missing or blank, or the product type is not a futures type (`UsdM` or `CoinM`).
    pub fn new(
        core: ExecutionClientCore,
        config: BinanceExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        let product_type = config.product_type;
        match product_type {
            BinanceProductType::UsdM | BinanceProductType::CoinM => {}
            _ => {
                anyhow::bail!(
                    "BinanceFuturesExecutionClient requires UsdM or CoinM product type, was {product_type:?}"
                );
            }
        }

        let (api_key, api_secret) = resolve_execution_credentials(&config)?;
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let clock = get_atomic_clock_realtime();
        let socket_factory = SocketControlFactory::new(core.client_id, Some(*BINANCE_VENUE));

        let http_client = BinanceFuturesHttpClient::new(
            product_type,
            config.environment,
            clock,
            Some(api_key.clone()),
            Some(api_secret.clone()),
            config.base_url_http.clone(),
            Some(config.recv_window_ms),
            None, // timeout_secs
            proxy_url.clone(),
            config.treat_expired_as_canceled,
        )
        .context("failed to construct Binance Futures HTTP client")?
        .with_retry_config(config.retry_config());

        let ws_trading_client = if config.use_ws_trading && product_type == BinanceProductType::UsdM
        {
            let ws_trading_url =
                config
                    .base_url_ws_trading
                    .clone()
                    .or_else(|| match config.environment {
                        BinanceEnvironment::Testnet | BinanceEnvironment::Demo => {
                            Some(BINANCE_FUTURES_USD_WS_API_TESTNET_URL.to_string())
                        }
                        _ => Some(BINANCE_FUTURES_USD_WS_API_URL.to_string()),
                    });

            Some(
                BinanceFuturesWsTradingClient::new(
                    ws_trading_url,
                    api_key,
                    api_secret,
                    Some(BINANCE_WS_HEARTBEAT_SECS),
                    config.transport_backend,
                )
                .with_proxy(proxy_url)
                .with_recv_window(Some(config.recv_window_ms))
                .with_socket_control(socket_factory.control("binance-futures-trading")),
            )
        } else {
            None
        };

        let emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            core.account_type,
            core.base_currency,
        );

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            config: Arc::new(config),
            emitter,
            dispatch_state: Arc::new(WsDispatchState::default()),
            position_check_id: Rc::default(),
            pending_modifies: Arc::new(DashMap::new()),
            product_type,
            http_client,
            ws_client: Arc::new(Mutex::new(None)),
            socket_factory,
            ws_trading_client,
            instrument_subscription: None,
            listen_key: Arc::new(RwLock::new(None)),
            recovery_listen_key: Arc::new(RwLock::new(None)),
            cancellation_token: CancellationToken::new(),
            triggered_algo_order_ids: Arc::new(AtomicSet::new()),
            ws_task: Arc::new(tokio::sync::Mutex::new(TaskSlot::new())),
            dispatch_ctx: Weak::new(),
            recovery_lock: Arc::new(tokio::sync::Mutex::new(())),
            recovery_tx: None,
            session_tasks,
            pending_tasks,
            is_hedge_mode: AtomicBool::new(false),
            shutdown_errors: Vec::new(),
        })
    }

    fn restore_active_orders(&self) -> anyhow::Result<()> {
        for order in crate::common::execution::active_orders(&self.core) {
            let Some(instrument) = self
                .http_client
                .instrument_reconciliation(&order.instrument_id())
            else {
                continue;
            };

            let (_, venue_position_id) = resolve_order_position_identity(
                self.is_hedge_mode(),
                self.config.use_position_ids,
                &order,
            )
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to restore Binance Futures order {}: {e}",
                    order.client_order_id()
                )
            })?;

            self.dispatch_state.restore_order(
                &order,
                venue_position_id,
                instrument.price_precision(),
            );
        }

        Ok(())
    }

    /// Returns whether the account is in hedge mode (dual side position).
    #[must_use]
    pub fn is_hedge_mode(&self) -> bool {
        self.is_hedge_mode.load(Ordering::Acquire)
    }

    fn resolve_algo_lookup(
        &self,
        client_order_id: Option<ClientOrderId>,
        params: Option<&Params>,
    ) -> BinanceFuturesAlgoLookup {
        if params.and_then(|p| p.get_bool(BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM)) == Some(true) {
            return BinanceFuturesAlgoLookup::AlgoId;
        }

        let Some(client_order_id) = client_order_id else {
            return BinanceFuturesAlgoLookup::ClientAlgoId(None);
        };
        let cache = self.core.cache();
        match cache.order(&client_order_id) {
            Some(order) => BinanceFuturesAlgoLookup::for_order(&order, &self.dispatch_state),
            None => BinanceFuturesAlgoLookup::ClientAlgoId(None),
        }
    }

    /// Returns a clone of the HTTP client's instruments cache Arc.
    #[doc(hidden)]
    #[must_use]
    pub fn instruments_cache(&self) -> Arc<DashMap<ustr::Ustr, BinanceFuturesInstrument>> {
        self.http_client.instruments_cache()
    }

    /// Converts Binance futures account info to Nautilus account state.
    fn create_account_state(&self, account_info: &BinanceFuturesAccountInfo) -> AccountState {
        Self::create_account_state_from(
            account_info,
            self.core.account_id,
            self.core.account_type,
            self.config.bnfcr_currency,
            self.clock,
        )
    }

    fn create_account_state_from(
        account_info: &BinanceFuturesAccountInfo,
        account_id: AccountId,
        account_type: AccountType,
        bnfcr_currency: Currency,
        clock: &'static AtomicTime,
    ) -> AccountState {
        let ts_now = clock.get_time_ns();

        let balances: Vec<AccountBalance> = account_info
            .assets
            .iter()
            .filter_map(|b| {
                if b.wallet_balance.is_zero() {
                    return None;
                }

                let currency = normalize_futures_asset(b.asset, bnfcr_currency);
                AccountBalance::from_total_and_free(b.wallet_balance, b.available_balance, currency)
                    .ok()
            })
            .collect();

        // Emit account-wide (cross-margin) margin balances per collateral asset.
        // Binance reports per-asset `initialMargin` / `maintMargin` which covers both
        // USDT-M (typically USDT, or USDT+BNB under multi-assets mode) and COIN-M
        // (one entry per base coin, e.g. BTC / ETH).
        let mut margins: Vec<MarginBalance> = Vec::new();

        for asset in &account_info.assets {
            let initial_dec = asset.initial_margin.unwrap_or_default();
            let maint_dec = asset.maint_margin.unwrap_or_default();

            if initial_dec.is_zero() && maint_dec.is_zero() {
                continue;
            }

            let currency = normalize_futures_asset(asset.asset, bnfcr_currency);
            let initial = Money::from_decimal(initial_dec, currency)
                .unwrap_or_else(|_| Money::zero(currency));
            let maintenance =
                Money::from_decimal(maint_dec, currency).unwrap_or_else(|_| Money::zero(currency));
            margins.push(MarginBalance::new(initial, maintenance, None));
        }

        let mut info = IndexMap::new();

        let mut push_decimal = |key: &str, val: Option<Decimal>| {
            if let Some(decimal) = val {
                info.insert(
                    key.to_string(),
                    serde_json::Value::from(decimal.to_string()),
                );
            }
        };
        push_decimal("total_wallet_balance", account_info.total_wallet_balance);
        push_decimal("total_margin_balance", account_info.total_margin_balance);
        push_decimal("total_initial_margin", account_info.total_initial_margin);
        push_decimal("total_maint_margin", account_info.total_maint_margin);
        push_decimal(
            "total_unrealized_profit",
            account_info.total_unrealized_profit,
        );
        push_decimal(
            "total_cross_wallet_balance",
            account_info.total_cross_wallet_balance,
        );
        push_decimal("total_cross_unpnl", account_info.total_cross_un_pnl);
        push_decimal("available_balance", account_info.available_balance);
        push_decimal("max_withdraw_amount", account_info.max_withdraw_amount);

        let info = if info.is_empty() {
            None
        } else {
            Some(Params::new(info))
        };

        AccountState::new(
            account_id,
            account_type,
            balances,
            margins,
            true, // reported
            UUID4::new(),
            ts_now,
            ts_now,
            None, // base currency
        )
        .with_info(info)
    }

    async fn refresh_account_state(&self) -> anyhow::Result<AccountState> {
        let account_info = match self.http_client.query_account().await {
            Ok(info) => info,
            Err(e) => anyhow::bail!("Binance Futures account state request failed: {e}"),
        };

        Ok(self.create_account_state(&account_info))
    }

    fn update_account_state(&self) {
        let http_client = self.http_client.clone();
        let account_id = self.core.account_id;
        let account_type = self.core.account_type;
        let bnfcr_currency = self.config.bnfcr_currency;
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("query_account", async move {
            let account_info = http_client
                .query_account()
                .await
                .context("Binance Futures account state request failed")?;
            let account_state = Self::create_account_state_from(
                &account_info,
                account_id,
                account_type,
                bnfcr_currency,
                clock,
            );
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

    async fn init_hedge_mode(&self) -> anyhow::Result<bool> {
        let response = self.http_client.query_hedge_mode().await?;
        Ok(response.dual_side_position)
    }

    /// Returns whether the WS trading client is connected and active.
    fn ws_trading_active(&self) -> bool {
        self.ws_trading_client
            .as_ref()
            .is_some_and(|c| c.is_active())
    }

    fn submit_order_internal(
        &self,
        cmd: &SubmitOrder,
        lifetime: FuturesOrderLifetime,
        position_side: Option<BinancePositionSide>,
        venue_position_id: Option<PositionId>,
    ) -> anyhow::Result<()> {
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;

        let emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;
        let command_id = cmd.command_id;
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let instrument_id = order.instrument_id();
        let order_side = order.order_side();
        let order_type = order.order_type();
        let quantity = order.quantity();
        let time_in_force = lifetime.time_in_force;
        let good_till_date = lifetime.good_till_date;
        let price = order.price();
        let trigger_price = order.trigger_price();
        let reduce_only = order.is_reduce_only();
        let post_only = order.is_post_only();
        let activation_price = order.activation_price();
        let trailing_offset = order.trailing_offset();
        let trigger_type = order.trigger_type();

        let close_position = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_bool(PARAMS_CLOSE_POSITION))
            .unwrap_or(false);
        let rpi = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_bool("rpi"))
            .unwrap_or(false);

        let use_algo_api = is_algo_order_type(order_type);
        let use_ws = self.ws_trading_active() && !use_algo_api;
        if !use_ws && let Err(e) = self.http_client.execution_precisions_by_id(instrument_id) {
            let reason = OrderDeniedReason::ValidationFailed {
                detail: e.to_string(),
            };

            self.emitter
                .emit_order_denied(&order, &reason.to_string(), Some(command_id));
            return Ok(());
        }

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
                is_quote_quantity: false,
                venue_position_id,
            },
        );

        let price_match = cmd
            .params
            .as_ref()
            .and_then(|p| p.get_str("price_match"))
            .map(BinancePriceMatch::from_param)
            .transpose()?;

        let callback_rate = trailing_offset
            .map(trailing_offset_to_callback_rate_string)
            .transpose()?;

        let working_type = match trigger_type {
            Some(TriggerType::MarkPrice) => Some(BinanceWorkingType::MarkPrice),
            Some(TriggerType::LastPrice | TriggerType::Default) => {
                Some(BinanceWorkingType::ContractPrice)
            }
            _ => None,
        };

        // Non-algo orders can route through WS trading API when active
        if use_ws {
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let dispatch_state = self.dispatch_state.clone();

            let symbol = format_binance_symbol(&instrument_id);
            let binance_side = BinanceSide::try_from(order_side)?;
            let binance_order_type = order_type_to_binance_futures(order_type)?;
            let binance_tif = if rpi {
                BinanceTimeInForce::Rpi
            } else if post_only {
                BinanceTimeInForce::Gtx
            } else {
                BinanceTimeInForce::try_from(time_in_force)?
            };

            let requires_time_in_force = matches!(
                order_type,
                OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
            );

            let client_id_str =
                encode_broker_id(&client_order_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID);

            let params = BinanceNewOrderParams {
                symbol,
                side: binance_side,
                order_type: binance_order_type,
                time_in_force: if requires_time_in_force {
                    Some(binance_tif)
                } else {
                    None
                },
                quantity: Some(quantity.to_string()),
                price: if price_match.is_some() {
                    None
                } else {
                    price.map(|p| p.to_string())
                },
                new_client_order_id: Some(client_id_str),
                stop_price: trigger_price.map(|p| p.to_string()),
                reduce_only: reduce_only_param(reduce_only, position_side),
                position_side,
                close_position: None,
                activation_price: activation_price.map(|p| p.to_string()),
                callback_rate,
                working_type,
                price_protect: None,
                new_order_resp_type: None,
                good_till_date,
                recv_window: None,
                price_match,
                self_trade_prevention_mode: None,
            };

            self.emitter.emit_order_submitted(&order, Some(command_id));

            // Pre-register before sending to avoid response racing the insert
            let request_id = ws_client.next_request_id();
            dispatch_state.pending_requests.insert(
                request_id.clone(),
                PendingRequest {
                    command_id: Some(command_id),
                    client_order_id,
                    venue_order_id: None,
                    operation: PendingOperation::Place,
                    cancel_identity: None,
                },
            );

            self.spawn_task("submit_order_ws", async move {
                if let Err(e) = ws_client
                    .place_order_with_id(request_id.clone(), params)
                    .await
                {
                    dispatch_state.pending_requests.remove(&request_id);
                    log::warn!("WS submit request failed for {client_order_id}: {e}");
                    anyhow::bail!("WS submit order failed: {e}");
                }
                Ok(())
            });

            return Ok(());
        }

        let http_client = self.http_client.clone();
        let dispatch_state = self.dispatch_state.clone();

        self.emitter.emit_order_submitted(&order, Some(command_id));

        self.spawn_task("submit_order", async move {
            let result = if use_algo_api {
                http_client
                    .submit_algo_order_with_post_only(
                        account_id,
                        instrument_id,
                        client_order_id,
                        order_side,
                        order_type,
                        quantity,
                        time_in_force,
                        price,
                        trigger_price,
                        reduce_only,
                        post_only,
                        close_position,
                        position_side,
                        activation_price,
                        callback_rate,
                        working_type,
                        good_till_date,
                    )
                    .await
            } else {
                http_client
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
                        reduce_only,
                        post_only,
                        rpi,
                        position_side,
                        price_match,
                        good_till_date,
                    )
                    .await
            };

            match result {
                Ok(report) => {
                    log::debug!(
                        "Order submit accepted: client_order_id={}, venue_order_id={}",
                        client_order_id,
                        report.venue_order_id
                    );
                }
                Err(e) => {
                    // Keep order registered on ambiguous evidence - if HTTP failed due to
                    // timeout but the order reached Binance, WebSocket updates will still
                    // arrive. The order resolves via the stream or reconciliation.
                    let http_error = e.downcast_ref::<BinanceFuturesHttpError>();
                    let failure = http_error.map_or_else(
                        || CommandFailure::Ambiguous(e.to_string()),
                        classify_futures_http_failure,
                    );

                    match failure {
                        CommandFailure::Ambiguous(reason) => {
                            log::warn!(
                                "Ambiguous submit failure for {client_order_id}, awaiting reconciliation: {reason}"
                            );
                        }
                        CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                            let due_post_only = classify_submit_order_error(&e);
                            let ts_now = clock.get_time_ns();

                            let rejected = OrderRejected::new(
                                trader_id,
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                account_id,
                                format!("submit-order-error: {}", sanitize_reason(&reason)).into(),
                                UUID4::new(),
                                ts_now,
                                ts_now,
                                false,
                                due_post_only,
                                Some(command_id),
                            );

                            dispatch_state.cleanup_terminal(client_order_id);
                            emitter.send_order_event(OrderEventAny::Rejected(rejected));
                        }
                    }

                    return Err(e);
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_order_internal(&self, cmd: &CancelOrder) {
        let command = cmd.clone();

        // Non-triggered algo orders use algo cancel endpoint, triggered use regular
        let algo = self
            .core
            .cache()
            .order(&command.client_order_id)
            .filter(|order| is_algo_order_type(order.order_type()))
            .map(|order| CancelTarget::from(&*order));
        let is_algo = algo.is_some();
        let promoted_venue_order_id =
            algo.and_then(|target| self.dispatch_state.bound_algo_order_id(target));
        let use_algo_cancel = should_use_algo_cancel(
            is_algo,
            self.triggered_algo_order_ids
                .contains(&command.client_order_id),
            promoted_venue_order_id.is_some(),
        );

        let emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;
        let instrument_id = command.instrument_id;
        let venue_order_id =
            cancel_venue_order_id(is_algo, command.venue_order_id, promoted_venue_order_id);
        let client_order_id = command.client_order_id;

        if self.deny_conflicting_cancel(&command, command.venue_order_id)
            || venue_order_id != command.venue_order_id
                && self.deny_conflicting_cancel(&command, venue_order_id)
        {
            return;
        }

        let target = CancelTarget {
            client_order_id,
            instrument_id,
            venue_order_id: venue_order_id.or(command.venue_order_id),
        };

        self.dispatch_state.register_cancels(iter::once(target));

        // Non-algo cancels can route through WS trading API when active
        if self.ws_trading_active() && !use_algo_cancel {
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let dispatch_state = self.dispatch_state.clone();

            let mut cancel_builder = BinanceCancelOrderParamsBuilder::default();
            cancel_builder.symbol(format_binance_symbol(&instrument_id));

            if let Some(venue_id) = venue_order_id {
                match venue_id.inner().parse::<i64>() {
                    Ok(order_id) => {
                        cancel_builder.order_id(order_id);
                    }
                    Err(e) => {
                        log::warn!(
                            "Unable to parse venue_order_id {venue_id} for cancel {client_order_id}, canceling by client_order_id: {e}"
                        );
                    }
                }
            }

            cancel_builder.orig_client_order_id(encode_broker_id(
                &client_order_id,
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            ));

            let params = cancel_builder.build().unwrap();

            // Pre-register before sending to avoid response racing the insert
            let request_id = ws_client.next_request_id();
            dispatch_state.pending_requests.insert(
                request_id.clone(),
                PendingRequest {
                    command_id: Some(command.command_id),
                    client_order_id,
                    venue_order_id,
                    operation: PendingOperation::Cancel,
                    cancel_identity: None,
                },
            );

            let http_client = self.http_client.clone();
            self.spawn_task("cancel_order_ws", async move {
                let mut params = params;
                http_client
                    .inner()
                    .resolve_order_identity(
                        &params.symbol,
                        &mut params.order_id,
                        &mut params.orig_client_order_id,
                        false,
                    )
                    .await
                    .inspect_err(|e| {
                        dispatch_state.pending_requests.remove(&request_id);
                        let ts_now = clock.get_time_ns();

                        let rejected = OrderCancelDenied::new(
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
                            Some(command.command_id),
                        );

                        emitter.send_order_event(OrderEventAny::CancelDenied(rejected));
                    })?;

                let result = ws_client
                    .cancel_order_with_id(request_id.clone(), params)
                    .await;

                if let Err(e) = result {
                    dispatch_state.pending_requests.remove(&request_id);
                    log::warn!("WS cancel request failed for {client_order_id}: {e}");
                    anyhow::bail!("WS cancel order failed: {e}");
                }
                Ok(())
            });

            return;
        }

        let http_client = self.http_client.clone();
        let cancels_unresolved = self.dispatch_state.cancels_unresolved.clone();

        self.spawn_task("cancel_order", async move {
            let result = cancel_order_http(
                &http_client, instrument_id, venue_order_id, client_order_id, use_algo_cancel,
            ).await;

            match result {
                Ok(()) => {
                    cancels_unresolved.remove(&client_order_id);
                    log::debug!("Cancel request accepted: client_order_id={client_order_id}");
                }
                Err(e) => {
                    let failure = e.downcast_ref::<BinanceFuturesHttpError>().map_or_else(
                        || CommandFailure::Ambiguous(e.to_string()),
                        classify_futures_http_failure,
                    );

                    match failure {
                        CommandFailure::Ambiguous(reason) => {
                            log::warn!(
                                "Ambiguous cancel failure for {client_order_id}, awaiting reconciliation: {reason}"
                            );
                        }
                        CommandFailure::NotSent(reason) => {
                            let ts_now = clock.get_time_ns();

                            let rejected = OrderCancelDenied::new(
                                trader_id,
                                command.strategy_id,
                                command.instrument_id,
                                client_order_id,
                                format!("cancel-order-error: {}", sanitize_reason(&reason)).into(),
                                UUID4::new(),
                                ts_now,
                                ts_now,
                                command.venue_order_id,
                                Some(account_id),
                                Some(command.command_id),
                            );

                            emitter.send_order_event(OrderEventAny::CancelDenied(rejected));
                        }
                        CommandFailure::VenueRejected(reason) => {
                            let ts_now = clock.get_time_ns();

                            let rejected = OrderCancelRejected::new(
                                trader_id,
                                command.strategy_id,
                                command.instrument_id,
                                client_order_id,
                                format!("cancel-order-error: {}", sanitize_reason(&reason)).into(),
                                UUID4::new(),
                                ts_now,
                                ts_now,
                                false,
                                command.venue_order_id,
                                Some(account_id),
                                Some(command.command_id),
                            );

                            emitter.send_order_event(OrderEventAny::CancelRejected(rejected));
                        }
                    }

                    return Err(e);
                }
            }

            Ok(())
        });
    }

    fn deny_conflicting_cancel(
        &self,
        cmd: &CancelOrder,
        venue_order_id: Option<VenueOrderId>,
    ) -> bool {
        let Some(id) = venue_order_id else {
            return false;
        };

        // A queued child update can lose a cache ownership conflict after dispatch promotion
        let conflicts = |id| venue_order_id_conflicts(&self.core.cache(), cmd.client_order_id, id);
        let numeric = id
            .as_str()
            .parse::<i64>()
            .ok()
            .map(|value| VenueOrderId::new(value.to_string()));

        if !conflicts(id)
            && !numeric.is_some_and(|canonical| canonical != id && conflicts(canonical))
        {
            return false;
        }

        let now = self.clock.get_time_ns();

        let denied = OrderCancelDenied::new(
            self.core.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            format!("Venue order ID {id} belongs to another order").into(),
            UUID4::new(),
            now,
            now,
            cmd.venue_order_id,
            Some(self.core.account_id),
            Some(cmd.command_id),
        );

        self.emitter
            .send_order_event(OrderEventAny::CancelDenied(denied));
        true
    }

    fn cancel_all_orders_for_side(&self, cmd: &CancelAllOrders) -> anyhow::Result<()> {
        // Cancel-all has no side parameter, and batch covers regular orders only
        let (regular_cancels, algo_cancels): (Vec<CancelOrder>, Vec<CancelOrder>) = {
            let cache = self.core.cache();
            let mut regular = Vec::new();
            let mut algo = Vec::new();

            for order in cache.orders_open(
                None,
                Some(&cmd.instrument_id),
                None,
                Some(&self.core.account_id),
                cmd.order_side,
            ) {
                let cancel_all_id = cmd.causation_id.unwrap_or(cmd.command_id);

                let cancel = CancelOrder {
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
                };

                if is_algo_order_type(order.order_type()) {
                    algo.push(cancel);
                } else {
                    regular.push(cancel);
                }
            }

            (regular, algo)
        };

        if regular_cancels.is_empty() && algo_cancels.is_empty() {
            log::debug!("No open orders to cancel for {}", cmd.instrument_id);
            return Ok(());
        }

        if !regular_cancels.is_empty() {
            self.batch_cancel_orders(BatchCancelOrders {
                trader_id: cmd.trader_id,
                client_id: cmd.client_id,
                strategy_id: cmd.strategy_id,
                instrument_id: cmd.instrument_id,
                cancels: regular_cancels,
                command_id: cmd.command_id,
                ts_init: cmd.ts_init,
                params: cmd.params.clone(),
                correlation_id: cmd.correlation_id,
                causation_id: cmd.causation_id,
            })?;
        }

        for cancel in &algo_cancels {
            self.cancel_order_internal(cancel);
        }

        Ok(())
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        crate::common::execution::spawn_task(&self.pending_tasks, description, fut);
    }

    fn begin_generation_shutdown(&mut self) {
        self.cancellation_token.cancel();
        self.abort_session_tasks();

        if let Some(client) = self.ws_client.lock().as_ref() {
            client.begin_shutdown();
        }

        if let Some(client) = self.ws_trading_client.as_ref() {
            client.begin_shutdown();
        }

        if let Ok(mut task_slot) = self.ws_task.try_lock() {
            task_slot.abort();
        }

        self.recovery_tx.take();

        self.abort_pending_tasks();
        self.core.clear_session_established();
    }

    fn abort_pending_tasks(&self) {
        crate::common::execution::abort_pending_tasks(&self.pending_tasks);
    }

    fn abort_session_tasks(&mut self) {
        self.position_check_id = Rc::default();
        self.session_tasks.begin_shutdown();
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        crate::common::execution::await_pending_tasks(&self.pending_tasks).await
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.finish_session_tasks().await.map_err(|e| {
            anyhow::anyhow!("Failed to terminate Binance Futures session tasks: {e}")
        })?;
        Ok(())
    }

    async fn finish_session_tasks(&self) -> Result<(), TaskShutdownError> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await?;
        Ok(())
    }

    fn create_dispatch_context(&mut self) -> Arc<DispatchCtx> {
        let seen_trade_ids = self.dispatch_state.seen_trade_ids();

        let dispatch_ctx = Arc::new(DispatchCtx {
            recovery: Mutex::default(),
            emitter: self.emitter.clone(),
            http_client: self.http_client.clone(),
            account_id: self.core.account_id,
            product_type: self.product_type,
            clock: self.clock,
            dispatch_state: self.dispatch_state.clone(),
            triggered_algo_ids: self.triggered_algo_order_ids.clone(),
            use_position_ids: self.config.use_position_ids,
            default_taker_fee: self.config.default_taker_fee,
            bnfcr_currency: self.config.bnfcr_currency,
            treat_expired_as_canceled: self.config.treat_expired_as_canceled,
            use_trade_lite: self.config.use_trade_lite,
            seen_trade_ids,
            cancellation_token: self.cancellation_token.clone(),
        });

        self.dispatch_ctx = Arc::downgrade(&dispatch_ctx);
        dispatch_ctx
    }

    async fn await_dispatch_task(&self) -> anyhow::Result<()> {
        let _recovery_guard = self.recovery_lock.lock().await;
        let mut task_slot = self.ws_task.lock().await;
        let Some(outcome) = finish_task(
            &mut task_slot,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .await
        else {
            return Ok(());
        };

        match outcome {
            TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => Ok(()),
            TaskJoinOutcome::Failed(e) => {
                Err(anyhow::anyhow!("Binance Futures dispatch task failed: {e}"))
            }
            TaskJoinOutcome::Incomplete => Err(anyhow::anyhow!(
                "Binance Futures dispatch task did not stop after abort"
            )),
        }
    }

    async fn close_listen_key_slot(
        &self,
        slot: &RwLock<Option<SecretString>>,
        context: &str,
    ) -> anyhow::Result<()> {
        let key = slot.read().clone();
        let Some(key) = key else {
            return Ok(());
        };

        self.http_client
            .close_listen_key(key.expose_secret())
            .await
            .with_context(|| context.to_string())?;
        let mut owned = slot.write();
        if owned.as_ref().map(SecretString::expose_secret) == Some(key.expose_secret()) {
            *owned = None;
        }
        Ok(())
    }

    async fn apply_futures_config(&self) -> anyhow::Result<()> {
        if let Some(ref leverages) = self.config.futures_leverages {
            for (symbol, leverage) in leverages {
                let params = BinanceSetLeverageParams {
                    symbol: symbol.clone(),
                    leverage: *leverage,
                    recv_window: None,
                };
                // Best-effort: a venue reject is non-fatal, but transport errors
                // propagate so an unhealthy connection still surfaces.
                match self.http_client.set_leverage(&params).await {
                    Ok(response) => {
                        log::info!("Set leverage {} {}X", response.symbol, response.leverage);
                    }
                    Err(BinanceFuturesHttpError::BinanceError { code, message, .. }) => {
                        log::warn!(
                            "Unable to set leverage for {symbol} to {leverage}x: [{code}] {message}; skipping (leverage init is best-effort)"
                        );
                    }
                    Err(e) => {
                        return Err(e).context(format!("failed to set leverage for {symbol}"));
                    }
                }
            }
        }

        if let Some(ref margin_types) = self.config.futures_margin_types {
            for (symbol, margin_type) in margin_types {
                let params = BinanceSetMarginTypeParams {
                    symbol: symbol.clone(),
                    margin_type: *margin_type,
                    recv_window: None,
                };

                match self.http_client.set_margin_type(&params).await {
                    Ok(_) => {
                        log::info!("Set {symbol} margin type to {margin_type:?}");
                    }
                    Err(BinanceFuturesHttpError::BinanceError { code: -4046, .. }) => {
                        log::debug!("{symbol} margin type already {margin_type:?}");
                    }
                    Err(e) => {
                        return Err(e).context(format!("failed to set margin type for {symbol}"));
                    }
                }
            }
        }

        Ok(())
    }
}

fn quantity_free_close_position_side(order: &BinanceFuturesAlgoOrder) -> Option<PositionSide> {
    let quantity_free = match order.quantity.as_deref() {
        None => true,
        Some(quantity) => quantity
            .parse::<Decimal>()
            .is_ok_and(|quantity| quantity.is_zero()),
    };

    if order.close_position != Some(true) || !quantity_free {
        return None;
    }

    match (order.side, order.position_side) {
        (BinanceSide::Sell, Some(BinancePositionSide::Long | BinancePositionSide::Both) | None) => {
            Some(PositionSide::Long)
        }
        (BinanceSide::Buy, Some(BinancePositionSide::Short | BinancePositionSide::Both) | None) => {
            Some(PositionSide::Short)
        }
        _ => None,
    }
}

fn restore_close_position_quantities(
    order_reports: &mut [OpenOrderStatusReport],
    position_reports: &[PositionStatusReport],
) {
    // Binance accepts close-all orders without quantity and reports the omitted value as either
    // absent or zero. Core reconciliation needs a positive quantity to materialize the order, so
    // the current position leg is the narrowest valid source.
    for order_report in order_reports {
        let Some(position_side) = order_report.quantity_free_close_position_side else {
            continue;
        };

        if order_report.report.quantity.is_positive() {
            continue;
        }

        let mut matching_positions = position_reports.iter().filter(|position| {
            position.account_id == order_report.report.account_id
                && position.instrument_id == order_report.report.instrument_id
                && position.position_side == position_side
        });
        let Some(position) = matching_positions.next() else {
            continue;
        };

        if matching_positions.next().is_some() {
            log::warn!(
                "Cannot restore close-position quantity for order {}: multiple {:?} position reports for {}",
                order_report.report.venue_order_id,
                position_side,
                order_report.report.instrument_id,
            );
            continue;
        }

        order_report.report.quantity = position.quantity;
    }
}

fn resolve_order_position_identity(
    is_hedge_mode: bool,
    use_position_ids: bool,
    order: &OrderAny,
) -> Result<(Option<BinancePositionSide>, Option<PositionId>), OrderDeniedReason> {
    let position_side =
        determine_position_side(is_hedge_mode, order.order_side(), order.is_reduce_only());
    let venue_position_id = make_venue_position_id(
        use_position_ids,
        order.instrument_id(),
        Some(position_side.unwrap_or(BinancePositionSide::Both)),
    )
    .map_err(|e| OrderDeniedReason::ValidationFailed {
        detail: e.to_string(),
    })?;
    Ok((position_side, venue_position_id))
}

fn validate_submit_position_id(
    submitted_position_id: Option<PositionId>,
    venue_position_id: Option<PositionId>,
) -> Result<(), OrderDeniedReason> {
    if let (Some(submitted_position_id), Some(venue_position_id)) =
        (submitted_position_id, venue_position_id)
        && submitted_position_id != venue_position_id
    {
        return Err(OrderDeniedReason::InvalidPositionId {
            position_id: submitted_position_id,
            detail: format!(
                "conflicts with canonical Binance Futures venue position ID {venue_position_id}; omit position_id while use_position_ids=true, or set use_position_ids=false for virtual hedging"
            ),
        });
    }
    Ok(())
}

fn build_futures_order_list_batch(
    orders: &[OrderAny],
    is_hedge_mode: bool,
    close_position: bool,
    price_match: Option<BinancePriceMatch>,
    product_type: BinanceProductType,
    use_gtd: bool,
    ts_now: UnixNanos,
) -> Result<Vec<BatchOrderItem>, String> {
    if orders.len() > 5 {
        return Err(format!(
            "Binance Futures batch order submission supports at most 5 orders, was {}",
            orders.len()
        ));
    }

    if close_position {
        return Err(
            "`close_position` is not supported for Binance Futures batch order submission"
                .to_string(),
        );
    }

    if orders.iter().any(is_grouped_order) {
        return Err(
            "Binance Futures linked order-list contingencies require adapter-level OCO-on-fill state"
                .to_string(),
        );
    }

    if let Some(order) = orders
        .iter()
        .find(|order| is_algo_order_type(order.order_type()))
    {
        return Err(OrderDeniedReason::UnsupportedOrderList {
            detail: format!(
                "Binance Futures batch submission does not support conditional order type {}",
                order.order_type()
            ),
        }
        .to_string());
    }

    let mut batch_items = Vec::with_capacity(orders.len());
    for order in orders {
        if price_match.is_some() && order.is_post_only() {
            return Err(OrderDeniedReason::unsupported_post_only().to_string());
        }

        if price_match.is_some() && order.order_type() != OrderType::Limit {
            return Err(format!(
                "price_match is not supported for order type {:?}",
                order.order_type()
            ));
        }

        let binance_side = BinanceSide::try_from(order.order_side()).map_err(|e| e.to_string())?;

        let binance_order_type =
            order_type_to_binance_futures(order.order_type()).map_err(|e| {
                OrderDeniedReason::UnsupportedOrderList {
                    detail: e.to_string(),
                }
                .to_string()
            })?;

        let lifetime = determine_futures_order_lifetime(
            product_type,
            order.order_type(),
            order.time_in_force(),
            order.expire_time(),
            order.is_post_only(),
            use_gtd,
            ts_now,
        )
        .map_err(|e| e.to_string())?;
        let binance_tif = if order.is_post_only() {
            BinanceTimeInForce::Gtx
        } else {
            BinanceTimeInForce::try_from(lifetime.time_in_force).map_err(|e| e.to_string())?
        };
        let position_side =
            determine_position_side(is_hedge_mode, order.order_side(), order.is_reduce_only());
        let requires_time_in_force = matches!(order.order_type(), OrderType::Limit);

        batch_items.push(BatchOrderItem {
            symbol: format_binance_symbol(&order.instrument_id()),
            side: binance_side_wire(binance_side).to_string(),
            order_type: binance_futures_order_type_wire(binance_order_type).to_string(),
            time_in_force: if requires_time_in_force {
                Some(binance_time_in_force_wire(binance_tif).to_string())
            } else {
                None
            },
            quantity: Some(order.quantity().to_string()),
            price: if price_match.is_some() {
                None
            } else {
                order.price().map(|price| price.to_string())
            },
            reduce_only: reduce_only_param(order.is_reduce_only(), position_side),
            new_client_order_id: Some(encode_broker_id(
                &order.client_order_id(),
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            )),
            stop_price: None,
            position_side: position_side.map(|side| binance_position_side_wire(side).to_string()),
            activation_price: None,
            callback_rate: None,
            working_type: None,
            price_protect: None,
            close_position: None,
            good_till_date: lifetime.good_till_date,
            price_match: price_match
                .and_then(binance_price_match_wire)
                .map(str::to_string),
            self_trade_prevention_mode: None,
        });
    }

    Ok(batch_items)
}

fn determine_futures_order_lifetime(
    product_type: BinanceProductType,
    order_type: OrderType,
    time_in_force: TimeInForce,
    expire_time: Option<UnixNanos>,
    post_only: bool,
    use_gtd: bool,
    ts_now: UnixNanos,
) -> Result<FuturesOrderLifetime, OrderDeniedReason> {
    if post_only
        && is_algo_order_type(order_type)
        && matches!(time_in_force, TimeInForce::Ioc | TimeInForce::Fok)
    {
        return Err(OrderDeniedReason::unsupported_post_only());
    }

    if time_in_force != TimeInForce::Gtd {
        return Ok(FuturesOrderLifetime {
            time_in_force,
            good_till_date: None,
        });
    }

    if !use_gtd {
        log::warn!(
            "Binance Futures omits goodTillDate because use_gtd=false. Enable manage_gtd_expiry on the submitting strategy"
        );
        return Ok(FuturesOrderLifetime {
            time_in_force: TimeInForce::Gtc,
            good_till_date: None,
        });
    }

    if !matches!(
        order_type,
        OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
    ) {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: format!("Binance Futures does not support GTD for order type {order_type:?}"),
        });
    }

    if post_only {
        return Err(OrderDeniedReason::unsupported_post_only());
    }

    if product_type != BinanceProductType::UsdM {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: format!("Binance {product_type:?} Futures does not support native GTD"),
        });
    }

    let expire_time = expire_time.ok_or(OrderDeniedReason::MissingExpireTime)?;
    let expire_ns = expire_time.as_u64();
    if !expire_ns.is_multiple_of(NANOSECONDS_IN_SECOND) {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: "Binance Futures goodTillDate requires whole-second precision".to_string(),
        });
    }

    let minimum_ns = ts_now
        .as_u64()
        .checked_add(BINANCE_GTD_MIN_LEAD_SECS * NANOSECONDS_IN_SECOND)
        .ok_or_else(|| OrderDeniedReason::ValidationFailed {
            detail: "Binance Futures GTD minimum timestamp overflow".to_string(),
        })?;

    if expire_ns <= minimum_ns {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: format!(
                "Binance Futures goodTillDate must be strictly greater than current time plus {BINANCE_GTD_MIN_LEAD_SECS} seconds"
            ),
        });
    }

    let good_till_date = expire_ns / NANOSECONDS_IN_MILLISECOND;
    if good_till_date >= BINANCE_GTD_MAX_MILLIS {
        return Err(OrderDeniedReason::ValidationFailed {
            detail: format!(
                "Binance Futures goodTillDate must be smaller than {BINANCE_GTD_MAX_MILLIS}"
            ),
        });
    }

    Ok(FuturesOrderLifetime {
        time_in_force,
        good_till_date: Some(i64::try_from(good_till_date).map_err(|e| {
            OrderDeniedReason::ValidationFailed {
                detail: e.to_string(),
            }
        })?),
    })
}

fn is_grouped_order(order: &OrderAny) -> bool {
    order.contingency_type().is_some()
        || order
            .linked_order_ids()
            .is_some_and(|linked_order_ids| !linked_order_ids.is_empty())
}

fn binance_side_wire(side: BinanceSide) -> &'static str {
    match side {
        BinanceSide::Buy => "BUY",
        BinanceSide::Sell => "SELL",
    }
}

fn binance_futures_order_type_wire(order_type: BinanceFuturesOrderType) -> &'static str {
    match order_type {
        BinanceFuturesOrderType::Limit => "LIMIT",
        BinanceFuturesOrderType::Market => "MARKET",
        BinanceFuturesOrderType::Stop => "STOP",
        BinanceFuturesOrderType::StopMarket => "STOP_MARKET",
        BinanceFuturesOrderType::TakeProfit => "TAKE_PROFIT",
        BinanceFuturesOrderType::TakeProfitMarket => "TAKE_PROFIT_MARKET",
        BinanceFuturesOrderType::TrailingStopMarket => "TRAILING_STOP_MARKET",
        BinanceFuturesOrderType::Liquidation => "LIQUIDATION",
        BinanceFuturesOrderType::Adl => "ADL",
        BinanceFuturesOrderType::Unknown => "UNKNOWN",
    }
}

fn binance_time_in_force_wire(time_in_force: BinanceTimeInForce) -> &'static str {
    match time_in_force {
        BinanceTimeInForce::Gtc => "GTC",
        BinanceTimeInForce::GteGtc => "GTE_GTC",
        BinanceTimeInForce::Ioc => "IOC",
        BinanceTimeInForce::Fok => "FOK",
        BinanceTimeInForce::Gtx => "GTX",
        BinanceTimeInForce::Gtd => "GTD",
        BinanceTimeInForce::Rpi => "RPI",
        BinanceTimeInForce::Unknown => "UNKNOWN",
    }
}

fn binance_position_side_wire(position_side: BinancePositionSide) -> &'static str {
    match position_side {
        BinancePositionSide::Both => "BOTH",
        BinancePositionSide::Long => "LONG",
        BinancePositionSide::Short => "SHORT",
        BinancePositionSide::Unknown => "UNKNOWN",
    }
}

fn binance_price_match_wire(price_match: BinancePriceMatch) -> Option<&'static str> {
    match price_match {
        BinancePriceMatch::None | BinancePriceMatch::Unknown => None,
        BinancePriceMatch::Opponent => Some("OPPONENT"),
        BinancePriceMatch::Opponent5 => Some("OPPONENT_5"),
        BinancePriceMatch::Opponent10 => Some("OPPONENT_10"),
        BinancePriceMatch::Opponent20 => Some("OPPONENT_20"),
        BinancePriceMatch::Queue => Some("QUEUE"),
        BinancePriceMatch::Queue5 => Some("QUEUE_5"),
        BinancePriceMatch::Queue10 => Some("QUEUE_10"),
        BinancePriceMatch::Queue20 => Some("QUEUE_20"),
    }
}

/// Classifies a submit-order error for the rejection event.
///
/// Returns `true` when the venue indicated a post-only (GTX) rejection. Logs
/// a hint when the error matches the UM/CM `dualSidePosition` sync rejection
/// (`-4531`), which is an account/setup mismatch rather than a routing fault.
pub(crate) fn classify_submit_order_error(err: &anyhow::Error) -> bool {
    let venue_code = err
        .downcast_ref::<BinanceFuturesHttpError>()
        .and_then(|be| match be {
            BinanceFuturesHttpError::BinanceError { code, .. } => Some(*code),
            _ => None,
        });

    if venue_code == Some(BINANCE_FUTURES_DUAL_SIDE_SYNC_REJECT_CODE) {
        log::warn!(
            "Order rejected by Binance Futures with code -4531 \
             (UM/CM dualSidePosition sync); confirm Portfolio Margin hedge mode \
             matches the order positionSide before resubmitting"
        );
    }
    venue_code == Some(BINANCE_GTX_ORDER_REJECT_CODE)
}

impl BinanceFuturesExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http_client = self.http_client.clone();
        let config = self.config.clone();
        let product_type = self.product_type;
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&http_client, &config, product_type, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(
        http_client: &BinanceFuturesHttpClient,
        config: &BinanceExecutionClientConfig,
        product_type: BinanceProductType,
        instrument: InstrumentAny,
    ) {
        let id = instrument.id();
        if id.venue != *BINANCE_VENUE || !is_instrument_for_product(&instrument, product_type) {
            return;
        }

        let Ok(selector) =
            BinanceInstrumentSelector::new(&config.instrument_provider, product_type)
        else {
            return;
        };

        let raw = http_client.instrument_metadata(id).ok();
        let (base, contract_type) = match &raw {
            Some(BinanceFuturesInstrument::UsdM(raw)) => {
                (Some(raw.base_asset), Some(raw.contract_type.as_str()))
            }
            Some(BinanceFuturesInstrument::CoinM(raw)) => {
                (Some(raw.base_asset), Some(raw.contract_type.as_str()))
            }
            None => (None, None),
        };

        let base = base.map_or_else(
            || {
                instrument
                    .base_currency()
                    .map(|currency| currency.code)
                    .or_else(|| instrument.underlying())
            },
            Some,
        );

        let contract_type = instrument
            .info()
            .and_then(|info| info.get_str(CONTRACT_TYPE_INFO_KEY))
            .or(contract_type);

        if selector.includes(
            id,
            instrument.raw_symbol().as_str(),
            base.as_ref().map_or("", |symbol| symbol.as_str()),
            instrument.quote_currency().code.as_str(),
            contract_type,
        ) {
            http_client.cache_reconciliation_instrument(instrument);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for BinanceFuturesExecutionClient {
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
        *BINANCE_VENUE
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(
            &self.http_client,
            &self.config,
            self.product_type,
            instrument,
        );
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn requires_authoritative_fills(&self) -> bool {
        true
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.core.session_established()
            && self.session_tasks.is_open()
            && self.pending_tasks.is_open()
        {
            return Ok(());
        }

        if !self.pending_tasks.is_open() || !self.session_tasks.is_open() {
            self.disconnect().await?;
        }

        let (api_key, api_secret) = resolve_execution_credentials(&self.config)?;
        let api_key = SecretString::from(api_key);
        let api_secret = SecretString::from(api_secret);
        self.subscribe_instruments();

        if !self.pending_tasks.is_open() {
            self.await_pending_tasks().await?;
            self.pending_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start Binance Futures task generation: {e}")
            })?;
        }

        if !self.session_tasks.is_open() {
            self.await_session_tasks().await?;
            self.await_dispatch_task().await?;
            self.session_tasks.start_generation().map_err(|e| {
                anyhow::anyhow!("Failed to start Binance Futures session generation: {e}")
            })?;
        }

        self.cancellation_token = CancellationToken::new();
        let cancellation_token = self.cancellation_token.clone();
        let ws_client = Arc::clone(&self.ws_client);
        let ws_trading_client = self.ws_trading_client.clone();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                cancellation_token.cancel();

                if let Some(client) = ws_client.lock().as_ref() {
                    client.begin_shutdown();
                }

                if let Some(client) = ws_trading_client {
                    client.begin_shutdown();
                }
            });

        let connect_result: anyhow::Result<()> = async {
        // Check hedge mode
        let is_hedge_mode = self
            .init_hedge_mode()
            .await
            .context("failed to query hedge mode")?;
        self.is_hedge_mode.store(is_hedge_mode, Ordering::Release);
        log::info!("Hedge mode (dual side position): {is_hedge_mode}");
        if is_hedge_mode != (self.core.oms_type == OmsType::Hedging) {
            log::warn!(
                "Binance Futures account position mode does not match the configured OMS type: \
                 dual_side_position={is_hedge_mode}, oms_type={:?}; set oms_type to match the account position mode",
                self.core.oms_type,
            );
        }

        let instruments = self
            .http_client
            .request_instruments_with_config(&self.config.instrument_provider)
            .await
            .context("failed to request Binance Futures instruments")?;

        if instruments.is_empty() {
            log::warn!("No instruments returned for Binance Futures");
        } else {
            log::debug!("Loaded {} Futures instruments", instruments.len());
        }
        self.core.set_instruments_initialized();

        self.restore_active_orders()?;

        // Apply configured leverage and margin types
        self.apply_futures_config()
            .await
            .context("failed to apply futures config")?;

        // Create listen key for user data stream
        log::debug!("Creating listen key for user data stream...");
        let listen_key_response = self
            .http_client
            .create_listen_key()
            .await
            .context("failed to create listen key")?;
        let listen_key = listen_key_response.into_listen_key();
        log::debug!("Listen key created successfully");

        {
            let mut key_guard = self.listen_key.write();
            *key_guard = Some(listen_key.clone());
        }

        let private_base_url = self.config.base_url_ws.clone().map_or_else(
            || get_ws_private_base_url(self.product_type, self.config.environment).to_string(),
            |url| {
                if self.product_type == BinanceProductType::UsdM
                    && self.config.environment == BinanceEnvironment::Live
                {
                    get_usdm_ws_route_base_url(&url, "private")
                } else {
                    url
                }
            },
        );

        let (recovery_tx, recovery_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        self.recovery_tx = Some(recovery_tx.clone());

        let dispatch_ctx = self.create_dispatch_context();

        let ws_build_params = WsBuildParams {
            product_type: self.product_type,
            environment: self.config.environment,
            api_key,
            api_secret,
            private_base_url: private_base_url.clone(),
            transport_backend: self.config.transport_backend,
            proxy_url: self.config.proxy_url.clone(),
            socket_factory: self.socket_factory.clone(),
        };

        let ws_client =
            build_and_connect_user_stream(&ws_build_params, listen_key.expose_secret()).await?;
        let stream = ws_client.stream();
        *self.ws_client.lock() = Some(ws_client);

        self.ws_task
            .lock()
            .await
            .spawn(run_user_stream_dispatch(
                stream,
                dispatch_ctx.clone(),
                recovery_tx.clone(),
                dispatch_user_stream_message,
            ))
            .map_err(|e| anyhow::anyhow!("failed to start user stream dispatch task: {e}"))?;

        // Start listen key keepalive task
        {
            let http_client = self.http_client.clone();
            let listen_key_ref = self.listen_key.clone();
            let cancel = self.cancellation_token.clone();
            let recovery_tx = recovery_tx.clone();
            let dispatch_ctx = dispatch_ctx.clone();

            self.session_tasks.spawn(async move {
                let mut interval =
                    tokio::time::interval(Duration::from_secs(LISTEN_KEY_KEEPALIVE_SECS));
                let mut consecutive_failures: u32 = 0;

                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let key = {
                                let guard = listen_key_ref.read();
                                guard.clone()
                            };

                            if let Some(ref key) = key {
                                match http_client.keepalive_listen_key(key.expose_secret()).await {
                                    Ok(()) => {
                                        log::debug!("Listen key keepalive sent successfully");
                                        consecutive_failures = 0;
                                    }
                                    Err(e) => {
                                        consecutive_failures += 1;
                                        log::warn!(
                                            "Listen key keepalive failed ({consecutive_failures}/{MAX_KEEPALIVE_FAILURES}): {e}",
                                        );

                                        if consecutive_failures >= MAX_KEEPALIVE_FAILURES {
                                            dispatch_ctx.capture_recovery_orders();
                                            if recovery_tx.send(()).is_err() {
                                                log::warn!("Recovery channel closed, keepalive exiting");
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        () = cancel.cancelled() => {
                            log::debug!("Listen key keepalive task cancelled");
                            break;
                        }
                    }
                }
            })?;
        }

        // Start listen key recovery driver task
        {
            let recovery_ctx = RecoveryCtx {
                report_client: self.recovery_report_client(),
                listen_key: self.listen_key.clone(),
                recovery_listen_key: self.recovery_listen_key.clone(),
                ws_client: self.ws_client.clone(),
                ws_task: self.ws_task.clone(),
                recovery_lock: self.recovery_lock.clone(),
                ws_build_params,
                dispatch_ctx,
                recovery_tx: recovery_tx.clone(),
            };
            let cancel = self.cancellation_token.clone();

            self.session_tasks.spawn(async move {
                run_recovery_driver(
                    recovery_ctx,
                    recovery_rx,
                    cancel,
                    dispatch_user_stream_message,
                )
                .await;
            })?;
        }

        // Request initial account state
        let account_state = self
            .refresh_account_state()
            .await
            .context("failed to request Binance Futures account state")?;

        if !account_state.balances.is_empty() {
            log::debug!(
                "Received account state with {} balance(s) and {} margin(s)",
                account_state.balances.len(),
                account_state.margins.len()
            );
        }

        self.emitter.send_account_state(account_state);

        crate::common::execution::await_account_registered(&self.core, self.core.account_id, 30.0)
            .await?;

        // Connect WS trading client (primary order transport for USD-M)
        if let Some(ref mut ws_trading) = self.ws_trading_client {
            match ws_trading.connect().await {
                Ok(()) => {
                    log::debug!("Connected to Binance Futures WS trading API");

                    let ws_trading_clone = ws_trading.clone();
                    let emitter = self.emitter.clone();
                    let account_id = self.core.account_id;
                    let clock = self.clock;
                    let dispatch_state = self.dispatch_state.clone();
                    let pending_modifies = self.pending_modifies.clone();

                    self.session_tasks.spawn(async move {
                        while let Some(msg) = ws_trading_clone.recv().await {
                            dispatch_ws_trading_message(
                                msg,
                                &emitter,
                                account_id,
                                clock,
                                &dispatch_state,
                                &pending_modifies,
                            );
                        }
                    })?;
                }
                Err(e) => {
                    log::warn!(
                        "Failed to connect WS trading API: {e}. \
                         Order operations will use HTTP fallback"
                    );
                }
            }
        }

        let refresh_mins = self.config.update_instruments_interval_mins;
        if refresh_mins > 0 {
            let http_client = self.http_client.clone();
            let provider = self.config.instrument_provider.clone();

            self.session_tasks.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(refresh_mins.saturating_mul(60)));
                interval.tick().await;

                loop {
                    interval.tick().await;

                    match http_client.request_instruments_with_config(&provider).await {
                        Ok(instruments) => log::debug!(
                            "Refreshed Binance Futures execution instruments: count={}",
                            instruments.len()
                        ),
                        Err(e) => {
                            log::warn!("Binance Futures execution instrument refresh failed: {e}");
                        }
                    }
                }
            })?;
        }

            Ok(())
        }
        .await;

        if let Err(e) = connect_result {
            self.recovery_tx.take();
            self.cancellation_token.cancel();
            self.abort_session_tasks();
            self.abort_pending_tasks();

            if let Some(client) = self.ws_client.lock().as_ref() {
                client.begin_shutdown();
            }

            if let Some(client) = self.ws_trading_client.as_ref() {
                client.begin_shutdown();
            }

            if let Some(ref mut ws_trading) = self.ws_trading_client
                && let Err(e) = ws_trading.disconnect().await
            {
                self.shutdown_errors.push(format!(
                    "Binance Futures trading WebSocket shutdown failed: {e}"
                ));
            }

            let session_drained = match self.finish_session_tasks().await {
                Ok(()) => true,
                Err(e) => {
                    let drained = matches!(e, TaskShutdownError::Join(_));
                    self.shutdown_errors.push(format!(
                        "Failed to terminate Binance Futures session tasks: {e}"
                    ));
                    drained
                }
            };

            if session_drained && let Err(e) = self.await_dispatch_task().await {
                self.shutdown_errors.push(e.to_string());
            }

            let ws_client = self.ws_client.lock().clone();
            if let Some(mut ws_client) = ws_client {
                match ws_client.close().await {
                    Ok(()) => *self.ws_client.lock() = None,
                    Err(e) => self.shutdown_errors.push(format!(
                        "Binance Futures stream close after failed startup failed: {e}"
                    )),
                }
            }

            if let Err(e) = self
                .close_listen_key_slot(
                    &self.listen_key,
                    "failed to close listen key after failed startup",
                )
                .await
            {
                self.shutdown_errors.push(e.to_string());
            }

            if let Err(e) = self
                .close_listen_key_slot(
                    &self.recovery_listen_key,
                    "failed to close recovery listen key after failed startup",
                )
                .await
            {
                self.shutdown_errors.push(e.to_string());
            }

            if let Err(e) = self.await_pending_tasks().await {
                self.shutdown_errors.push(e.to_string());
            }

            if self.shutdown_errors.is_empty() {
                return Err(e);
            }
            let shutdown_errors = std::mem::take(&mut self.shutdown_errors);
            return Err(e.context(format!(
                "Binance Futures startup teardown failed: {}",
                shutdown_errors.join("; ")
            )));
        }

        setup_guard.disarm();
        self.core.set_session_established();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        // Drop the recovery tx so the driver exits its recv loop
        self.recovery_tx.take();

        // Cancel all background tasks
        self.cancellation_token.cancel();
        self.abort_session_tasks();
        self.abort_pending_tasks();

        if let Some(client) = self.ws_client.lock().as_ref() {
            client.begin_shutdown();
        }

        if let Some(client) = self.ws_trading_client.as_ref() {
            client.begin_shutdown();
        }

        if let Some(ref mut ws_trading) = self.ws_trading_client
            && let Err(e) = ws_trading.disconnect().await
        {
            self.shutdown_errors.push(format!(
                "Binance Futures trading WebSocket shutdown failed: {e}"
            ));
        }

        let session_drained = match self.finish_session_tasks().await {
            Ok(()) => true,
            Err(e) => {
                let drained = matches!(e, TaskShutdownError::Join(_));
                self.shutdown_errors.push(format!(
                    "Failed to terminate Binance Futures session tasks: {e}"
                ));
                drained
            }
        };

        if session_drained && let Err(e) = self.await_dispatch_task().await {
            self.shutdown_errors.push(e.to_string());
        }

        // Close WebSocket
        let ws_client = self.ws_client.lock().clone();
        if let Some(mut ws_client) = ws_client {
            match ws_client.close().await {
                Ok(()) => *self.ws_client.lock() = None,
                Err(e) => {
                    self.shutdown_errors
                        .push(format!("Binance Futures stream close failed: {e}"));
                }
            }
        }

        // Close listen key
        if let Err(e) = self
            .close_listen_key_slot(&self.listen_key, "failed to close listen key")
            .await
        {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self
            .close_listen_key_slot(
                &self.recovery_listen_key,
                "failed to close recovery listen key",
            )
            .await
        {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = self.await_pending_tasks().await {
            self.shutdown_errors.push(e.to_string());
        }

        self.pending_modifies.clear();
        let unresolved = self.unresolved_cancellations().await;
        self.dispatch_state
            .cancels_unresolved
            .store(unresolved.iter().copied().collect());

        if !unresolved.is_empty() {
            let error = format!(
                "Unresolved cancellations at shutdown: client order IDs {unresolved:?}; venue orders may remain open"
            );
            log::error!("{error}");
            self.shutdown_errors.push(error);
        }

        self.core.clear_session_established();

        if !self.shutdown_errors.is_empty() {
            let shutdown_errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!(
                "Binance Futures shutdown failed: {}",
                shutdown_errors.join("; ")
            );
        }
        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn generate_order_status_report_task(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
        let client = self.report_client();
        let algo_lookup = self.resolve_algo_lookup(cmd.client_order_id, cmd.params.as_ref());
        let command = cmd.clone();
        let state = self.dispatch_state.clone();
        Some(ExecutionReportTask::new(
            async move {
                client
                    .collect_order_status_report(&command, algo_lookup, &state)
                    .await
            },
            Ok,
        ))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        let client = self.report_client();
        let command = cmd.clone();
        if cmd.open_only {
            let core = self.core.clone();
            let log_receipt_level = cmd.log_receipt_level;
            return Some(ExecutionReportTask::new(
                async move { client.collect_open_order_status_reports(&command).await },
                move |collected| collected.finish(&core, log_receipt_level),
            ));
        }

        Some(ExecutionReportTask::new(
            async move { client.collect_order_status_reports(&command).await },
            Ok,
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        let command = cmd.clone();

        let Some(id) = cmd
            .correlation_id
            .filter(|id| self.position_check_id.get() == Some(*id) && cmd.venue_order_id.is_none())
        else {
            let client = self.report_client();
            let dispatch = cmd.venue_order_id.map(|_| self.dispatch_ctx.clone());
            let use_position_ids = self.config.use_position_ids;
            return Some(ExecutionReportTask::new(
                async move { client.collect_fill_reports(command, None).await },
                move |collected| collected.finish_targeted(dispatch, use_position_ids),
            ));
        };

        let client = self.recovery_report_client();
        let candidates = self.fill_order_candidates(cmd);
        let core = self.core.clone();
        let emitter = self.emitter.clone();
        let dispatch_state = self.dispatch_state.clone();
        let use_position_ids = self.config.use_position_ids;
        let check = Rc::downgrade(&self.position_check_id);
        Some(ExecutionReportTask::new(
            async move { client.collect_fill_reports(command, Some(candidates)).await },
            move |mut collected| {
                anyhow::ensure!(
                    check.upgrade().is_some_and(|check| check.get() == Some(id)),
                    "Binance Futures position check superseded"
                );
                collected.validate_fills(&core.cache(), use_position_ids)?;
                collected.finish(&core, &emitter, &dispatch_state)
            },
        ))
    }

    fn generate_position_status_reports_task(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
        let client = self.report_client();
        let core = self.core.clone();
        let command = cmd.clone();
        let check = Rc::downgrade(&self.position_check_id);
        let check_id = (cmd.instrument_id.is_none() && cmd.start.is_none() && cmd.end.is_none())
            .then_some(cmd.command_id);
        Some(ExecutionReportTask::new(
            async move { client.collect_position_status_reports(&command).await },
            move |collected| {
                let reports = collected.finish(&core)?;

                if let (Some(id), Some(check)) = (check_id, check.upgrade()) {
                    check.set(Some(id));
                }

                Ok(reports)
            },
        ))
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let algo_lookup = self.resolve_algo_lookup(cmd.client_order_id, cmd.params.as_ref());
        self.report_client()
            .collect_order_status_report(cmd, algo_lookup, &self.dispatch_state)
            .await
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let client = self.report_client();
        if cmd.open_only {
            let collected = client.collect_open_order_status_reports(cmd).await?;
            return collected.finish(&self.core, cmd.log_receipt_level);
        }

        client.collect_order_status_reports(cmd).await
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let dispatch = cmd.venue_order_id.map(|_| self.dispatch_ctx.clone());
        self.report_client()
            .collect_fill_reports(cmd, None)
            .await?
            .finish_targeted(dispatch, self.config.use_position_ids)
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let collected = self
            .report_client()
            .collect_position_status_reports(cmd)
            .await?;
        collected.finish(&self.core)
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        log::info!("Generating ExecutionMassStatus (lookback_mins={lookback_mins:?})");

        let ts_now = self.clock.get_time_ns();
        let requested_start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| ts_now.saturating_sub(lookback));
        let complete_start = user_trades_complete_start(ts_now, ts_now);
        let (report_start, fill_start, mut reports_complete) = match requested_start {
            Some(start) if start < complete_start => (complete_start, Some(complete_start), false),
            Some(start) => (start, Some(start), true),
            None => (complete_start, None, false),
        };

        let position_cmd = GeneratePositionStatusReportsBuilder::default()
            .log_receipt_level(LogLevel::Off)
            .ts_init(ts_now)
            .start(Some(report_start))
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let report_client = self.report_client();
        let ((mut open_order_reports, mut deferred_algos), position_reports) = tokio::try_join!(
            report_client.collect_open_orders(None, ts_now),
            self.generate_position_status_reports(&position_cmd),
        )?;
        restore_close_position_quantities(&mut open_order_reports, &position_reports);
        let mut order_reports = IndexMap::<VenueOrderId, OrderStatusReport>::new();

        for report in open_order_reports.into_iter().map(|open| open.report) {
            let id = report.venue_order_id;
            anyhow::ensure!(
                order_reports
                    .get(&id)
                    .is_none_or(|order| order.instrument_id == report.instrument_id),
                "Binance Futures active order {id} is shared by multiple instruments",
            );
            order_reports.insert(id, report);
        }

        let mut instrument_ids: Vec<_> = order_reports
            .values()
            .map(|report| report.instrument_id)
            .chain(position_reports.iter().map(|report| report.instrument_id))
            .chain(deferred_algos.keys().copied())
            .collect();

        {
            let cache = self.core.cache();
            instrument_ids.extend(cache.external_order_claim_instrument_ids(None));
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
                    .map(|order| order.instrument_id()),
            );
            instrument_ids.extend(
                cache
                    .orders_inflight(
                        Some(&BINANCE_VENUE),
                        None,
                        None,
                        Some(&self.core.account_id),
                        None,
                    )
                    .into_iter()
                    .map(|order| order.instrument_id()),
            );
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
            instrument_ids.retain(|instrument_id| {
                cache.instrument(instrument_id).is_none_or(|instrument| {
                    is_instrument_for_product(instrument, self.product_type)
                })
            });
        }

        let selector =
            BinanceInstrumentSelector::new(&self.config.instrument_provider, self.product_type)?;
        instrument_ids.extend(
            self.http_client
                .instrument_ids_reconciliation()
                .into_iter()
                .filter(|id| selector.is_explicit(*id, &format_binance_symbol(id))),
        );

        instrument_ids.retain(|id| {
            id.venue == *BINANCE_VENUE && !self.config.instrument_provider.excludes(*id)
        });

        instrument_ids.sort_unstable();
        instrument_ids.dedup();

        let mut order_history = Vec::with_capacity(instrument_ids.len());
        let mut fill_reports = Vec::new();

        for instrument_id in instrument_ids {
            let Some(instrument) = self.http_client.instrument_reconciliation(&instrument_id)
            else {
                log::warn!(
                    "Dropping Binance Futures historical reports for unresolved instrument {instrument_id}"
                );
                reports_complete = false;
                continue;
            };

            let history = report_client
                .collect_order_history(
                    &instrument,
                    report_start,
                    ts_now,
                    deferred_algos.remove(&instrument_id).unwrap_or_default(),
                )
                .await;
            reports_complete &= history.complete;
            order_history.push(history);

            let fill_cmd = GenerateFillReportsBuilder::default()
                .log_receipt_level(LogLevel::Off)
                .ts_init(ts_now)
                .instrument_id(Some(instrument_id))
                .start(fill_start)
                .end(fill_start.map(|_| ts_now))
                .build()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let (fills, complete) = report_client
                .collect_fill_history(&fill_cmd, &instrument, Some((report_start, ts_now)))
                .await?;
            reports_complete &= complete;
            fill_reports.extend(fills);
        }

        {
            let cache = self.core.cache();
            let client_id = self.core.client_id;
            let mut client_order_ids = AHashMap::new();

            for report in order_reports.values() {
                let cached =
                    cached_report_order(&cache, report.client_order_id, report.venue_order_id);
                anyhow::ensure!(
                    !order_report_conflicts_with_cache(
                        &cache,
                        client_id,
                        report,
                        cached.as_deref()
                    ),
                    "Binance Futures active order {} for {} conflicts with cached order",
                    report.venue_order_id,
                    report.instrument_id,
                );
                anyhow::ensure!(
                    retain_client_order_identity(&mut client_order_ids, report, None),
                    "Binance Futures active order {} for {} shares a client order ID with another order",
                    report.venue_order_id,
                    report.instrument_id,
                );
            }

            let mut rejected_orders = AHashSet::new();
            let window = report_start..=ts_now;

            for history in order_history {
                reports_complete &= merge_futures_order_history(
                    &cache,
                    client_id,
                    &mut order_reports,
                    &mut client_order_ids,
                    &mut rejected_orders,
                    history,
                    &window,
                );
            }

            reports_complete &= retain_mass_status_fills(
                &cache,
                client_id,
                &order_reports,
                &rejected_orders,
                &mut fill_reports,
            );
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

        self.dispatch_state
            .restore_terminal_fills(&order_reports, &fill_reports);
        mass_status.add_order_reports(order_reports.into_values().collect());
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);
        mass_status.set_report_window(Some(report_start), reports_complete);

        Ok(Some(mass_status))
    }

    fn query_account(&self, _cmd: QueryAccount) -> anyhow::Result<()> {
        self.update_account_state();
        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        log::debug!("query_order: client_order_id={}", cmd.client_order_id);

        let algo_lookup = self.resolve_algo_lookup(Some(cmd.client_order_id), cmd.params.as_ref());

        let instrument = self
            .http_client
            .instrument_reconciliation(&cmd.instrument_id)
            .with_context(|| {
                format!(
                    "Binance Futures instrument {} is not loaded for reconciliation",
                    cmd.instrument_id
                )
            })?;

        let venue_order_id = cmd.venue_order_id.or(match algo_lookup {
            BinanceFuturesAlgoLookup::ChildId(id) => Some(id),
            _ => None,
        });

        let params =
            order_query_params(cmd.instrument_id, Some(cmd.client_order_id), venue_order_id)?;
        let venue_order_id = params.order_id.map(|id| VenueOrderId::new(id.to_string()));
        let client = self.recovery_report_client();
        let use_position_ids = self.config.use_position_ids;
        let emitter = self.emitter.clone();

        let cached = self.core.cache().order_owned(&cmd.client_order_id);
        let dispatch_state = self.dispatch_state.clone();
        let initial_update = dispatch_state.current_order_update(&cmd.client_order_id);
        let initial_child = dispatch_state.promoted_algo_order_id(&cmd.client_order_id);

        let dispatch_ctx = self.dispatch_ctx.clone();
        self.spawn_task("query_order", async move {
            let filled_qty = cached.as_ref().map_or_else(
                || Quantity::zero(instrument.size_precision()),
                Order::filled_qty,
            );

            let Some((mut report, algo)) = client
                .request_order_status(
                    &instrument,
                    params,
                    Some(cmd.client_order_id),
                    venue_order_id,
                    algo_lookup,
                    (!use_position_ids).then_some(filled_qty),
                )
                .await?
            else {
                return Ok(());
            };

            let algo_id = algo.map(|order| VenueOrderId::new(order.algo_id.to_string()));

            let matches_client = report.client_order_id == Some(cmd.client_order_id);
            anyhow::ensure!(
                matches_client || (cached.is_none() && cmd.venue_order_id.is_some()),
                "Binance Futures query returned a different client order ID"
            );

            let missing_fills = report.filled_qty > filled_qty;

            let amendment = cached
                .as_ref()
                .filter(|order| order.order_type() == OrderType::Limit)
                .filter(|order| has_current_amendment(order, &report));

            if let Some(order) = amendment {
                report.price = order.price();
            }

            // A parent acknowledgment can arrive while the query is in flight
            let promotion = cached.as_ref().filter(|order| {
                is_algo_order_type(order.order_type())
                    && Some(report.venue_order_id) != algo_id
                    && order
                        .venue_order_id()
                        .map_or(missing_fills, |id| Some(id) == algo_id)
            });

            let ensure_unchanged = || -> anyhow::Result<()> {
                anyhow::ensure!(
                    dispatch_state.current_order_update(&cmd.client_order_id) == initial_update,
                    "Binance Futures order changed during lookup"
                );
                Ok(())
            };

            if !missing_fills && promotion.is_none() {
                let identity = dispatch_state
                    .order_identities
                    .get_mut(&cmd.client_order_id);
                ensure_unchanged()?;
                anyhow::ensure!(
                    !cached
                        .as_ref()
                        .is_some_and(|order| dispatch_state.has_pending_limit_update(order)),
                    "Binance Futures order {} awaits a cached amendment",
                    cmd.client_order_id
                );

                if let Some(order) =
                    amendment.filter(|_| report.order_status != OrderStatus::Filled)
                {
                    report.quantity = order.quantity();
                }

                drop(identity);
                dispatch_state.cleanup_unfilled_algo_order(
                    Some(cmd.client_order_id),
                    algo_id,
                    &report,
                );
                report.venue_position_id = report.venue_position_id.filter(|_| use_position_ids);
                emitter.send_order_status_report(report);
                return Ok(());
            }

            let matches_venue_id = |id| id == report.venue_order_id || Some(id) == algo_id;
            anyhow::ensure!(
                venue_order_id.is_none_or(matches_venue_id)
                    && cached.as_ref().is_none_or(|order| {
                        order.instrument_id() == report.instrument_id
                            && order.account_id().is_none_or(|id| id == report.account_id)
                            && Some(order.order_side()) == report.order_side
                            && order.venue_order_id().is_none_or(matches_venue_id)
                    }),
                "Binance Futures queried order conflicts with the cached order"
            );

            let mut fills = if missing_fills {
                client
                    .collect_order_fills(&instrument, &report, cached.as_ref(), cmd.command_id)
                    .await?
            } else {
                Vec::new()
            };

            if !use_position_ids {
                clear_fill_position_ids(&mut fills);
            }

            let dispatch = dispatch_ctx.upgrade();
            let mut recovery = dispatch.as_ref().map(|ctx| ctx.recovery.lock());
            let mut identity = dispatch_state
                .order_identities
                .get_mut(&cmd.client_order_id);

            if let Some(order) = cached.as_ref() {
                ensure_unchanged()?;
                validate_recovery_quantity(order, &report)?;
                prepare_recovered_order(
                    &dispatch_state,
                    &emitter,
                    order,
                    &report,
                    algo_id,
                    identity.as_deref_mut(),
                    FillRecovery::Query(initial_child),
                )?;
            }

            if recovery
                .as_mut()
                .is_some_and(|state| state.defer_recovered_report(&report, &mut fills))
            {
                return Ok(());
            }

            report.venue_position_id = report.venue_position_id.filter(|_| use_position_ids);

            if missing_fills {
                emitter.send_order_with_fills(report, fills);
                return Ok(());
            }

            emitter.send_order_status_report(report);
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

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;
        if order.is_closed() {
            let client_order_id = order.client_order_id();
            log::warn!("Cannot submit closed order {client_order_id}");
            return Ok(());
        }

        let validated = match validate_order(self, &cmd, &order) {
            Ok(validated) => validated,
            Err(reason) => {
                self.emitter
                    .emit_order_denied(&order, &reason.to_string(), Some(cmd.command_id));
                return Ok(());
            }
        };

        self.submit_order_internal(
            &cmd,
            validated.lifetime,
            validated.position_side,
            validated.venue_position_id,
        )
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        if cmd.order_list.client_order_ids.is_empty() {
            log::debug!("submit_order_list called with empty order list");
            return Ok(());
        }

        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        let command_id = cmd.command_id;

        let (batch_items, venue_position_ids) = match self.prepare_order_list(&cmd, &orders) {
            Ok(prepared) => prepared,
            Err(reason) => {
                for order in &orders {
                    self.emitter
                        .emit_order_denied(order, &reason, Some(command_id));
                }

                return Ok(());
            }
        };

        for (order, venue_position_id) in orders.iter().zip(venue_position_ids) {
            self.dispatch_state.order_identities.insert(
                order.client_order_id(),
                OrderIdentity {
                    instrument_id: order.instrument_id(),
                    strategy_id: order.strategy_id(),
                    order_side: order.order_side(),
                    order_type: order.order_type(),
                    price: order.price(),
                    quantity: order.quantity(),
                    is_quote_quantity: false,
                    venue_position_id,
                },
            );

            self.emitter.emit_order_submitted(order, Some(command_id));
        }

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;
        let dispatch_state = self.dispatch_state.clone();

        self.spawn_task("submit_order_list", async move {
            match http_client.submit_order_list(&batch_items).await {
                Ok(results) => {
                    for (order, result) in orders.iter().zip(results.iter()) {
                        dispatch_order_list_result(
                            &emitter,
                            &dispatch_state,
                            order,
                            result,
                            clock,
                            Some(command_id),
                        );
                    }
                }
                Err(e) => {
                    let e = anyhow::Error::new(e);
                    let failure = e.downcast_ref::<BinanceFuturesHttpError>().map_or_else(
                        || CommandFailure::Ambiguous(e.to_string()),
                        classify_futures_http_failure,
                    );

                    match failure {
                        CommandFailure::Ambiguous(reason) => {
                            log::warn!(
                                "Ambiguous order-list submit failure, awaiting reconciliation: {reason}"
                            );
                        }
                        CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                            let ts_now = clock.get_time_ns();
                            let due_post_only = classify_submit_order_error(&e);
                            let reason = sanitize_reason(&reason);

                            for order in &orders {
                                let client_order_id = order.client_order_id();

                                let rejected = OrderRejected::new(
                                    trader_id,
                                    order.strategy_id(),
                                    order.instrument_id(),
                                    client_order_id,
                                    account_id,
                                    format!("submit-order-list-error: {reason}").into(),
                                    UUID4::new(),
                                    ts_now,
                                    ts_now,
                                    false,
                                    due_post_only,
                                    Some(command_id),
                                );

                                dispatch_state.cleanup_terminal(client_order_id);
                                emitter.send_order_event(OrderEventAny::Rejected(rejected));
                            }
                        }
                    }

                    return Err(e);
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        let order = {
            let cache = self.core.cache();
            cache.order(&cmd.client_order_id).map(|o| o.clone())
        };

        let order = match order_to_modify(order, &cmd) {
            Ok(order) => order,
            Err(reason) => {
                log::warn!("Cannot modify order {}: {reason}", cmd.client_order_id);
                let ts_init = self.clock.get_time_ns();

                let rejected = OrderModifyDenied::new(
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
                    Some(cmd.command_id),
                );

                self.emitter
                    .send_order_event(OrderEventAny::ModifyDenied(rejected));
                return Ok(());
            }
        };

        let http_client = self.http_client.clone();
        let emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let instrument_id = cmd.instrument_id;
        let venue_order_id = cmd.venue_order_id;
        let client_order_id = Some(cmd.client_order_id);
        let order_side = order.order_side();
        let quantity = cmd.quantity.unwrap_or_else(|| order.quantity());
        let price = cmd.price.or_else(|| order.price());

        let Some(price) = price else {
            log::warn!(
                "Cannot modify order {}: price required",
                cmd.client_order_id
            );
            let ts_init = self.clock.get_time_ns();

            let rejected = OrderModifyDenied::new(
                self.core.trader_id,
                cmd.strategy_id,
                cmd.instrument_id,
                cmd.client_order_id,
                "Price required for order modification".into(),
                UUID4::new(),
                ts_init, // no venue timestamp, rejected locally
                ts_init,
                cmd.venue_order_id,
                Some(self.core.account_id),
                Some(cmd.command_id),
            );

            self.emitter
                .send_order_event(OrderEventAny::ModifyDenied(rejected));
            return Ok(());
        };

        self.dispatch_state.sync_reconciled_limit(&order);
        let command = cmd;
        let clock = self.clock;
        let reduce_only = self.product_type == BinanceProductType::UsdM
            && !self.is_hedge_mode()
            && order.order_type() == OrderType::Limit
            && order.is_reduce_only();

        if self.ws_trading_active() {
            let ws_client = self.ws_trading_client.as_ref().unwrap().clone();
            let pending_modifies = self.pending_modifies.clone();

            let side = BinanceSide::try_from(order_side)?;
            let orig_client_order_id = Some(encode_broker_id(
                &command.client_order_id,
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            ));
            let order_id = venue_order_id
                .map(|id| id.inner().parse())
                .transpose()
                .context("failed to parse venue_order_id as numeric")?;

            let params = BinanceModifyOrderParams {
                symbol: format_binance_symbol(&instrument_id),
                order_id,
                orig_client_order_id,
                side,
                quantity: quantity.to_string(),
                price: price.to_string(),
                reduce_only: reduce_only.then(|| "true".to_string()),
                recv_window: None,
            };

            let request_id = ws_client.next_request_id();

            let pending = PendingModify {
                command_id: command.command_id,
                client_order_id: command.client_order_id,
                venue_order_id,
                strategy_id: order.strategy_id(),
                instrument_id: order.instrument_id(),
            };

            self.spawn_task("modify_order_ws", async move {
                let mut params = params;
                http_client
                    .inner()
                    .resolve_order_identity(
                        &params.symbol,
                        &mut params.order_id,
                        &mut params.orig_client_order_id,
                        true,
                    )
                    .await
                    .inspect_err(|e| {
                        let ts_now = clock.get_time_ns();

                        let rejected = OrderModifyDenied::new(
                            trader_id,
                            command.strategy_id,
                            command.instrument_id,
                            command.client_order_id,
                            format!(
                                "modify identity lookup failed before submission: {}",
                                sanitize_reason(&e.to_string())
                            )
                            .into(),
                            UUID4::new(),
                            ts_now,
                            ts_now,
                            command.venue_order_id,
                            Some(account_id),
                            Some(command.command_id),
                        );

                        emitter.send_order_event(OrderEventAny::ModifyDenied(rejected));
                    })?;

                pending_modifies.insert(request_id.clone(), pending);

                let result = ws_client
                    .modify_order_with_id(request_id.clone(), params)
                    .await;

                if let Err(e) = result {
                    pending_modifies.remove(&request_id);
                    log::warn!(
                        "WS modify request failed for {}: {e}",
                        command.client_order_id
                    );
                    anyhow::bail!("WS modify order failed: {e}");
                }

                Ok(())
            });

            return Ok(());
        }

        let dispatch_state = self.dispatch_state.clone();
        self.spawn_task("modify_order", async move {
            let result = http_client
                .modify_order_with_reduce_only(
                    account_id,
                    instrument_id,
                    venue_order_id,
                    client_order_id,
                    order_side,
                    quantity,
                    price,
                    reduce_only,
                )
                .await;

            match result {
                Ok(report) => {
                    // Serialize publication with stream amendments and fill recovery for tracked orders
                    let id = command.client_order_id;
                    let mut identity = dispatch_state.order_identities.get_mut(&id);

                    if dispatch_state.is_terminal(&id)
                        || dispatch_state.has_later_order_update(&id, report.ts_last)
                        || dispatch_state.record_order_update(id, report.venue_order_id, quantity, price, None) != Some(true)
                    {
                        return Ok(());
                    }

                    let updated_event = OrderUpdated::new(
                        trader_id,
                        command.strategy_id,
                        command.instrument_id,
                        id,
                        quantity,
                        UUID4::new(),
                        report.ts_last,
                        clock.get_time_ns(),
                        false,
                        Some(report.venue_order_id),
                        Some(account_id),
                        Some(price),
                        None,
                        None,
                        false, // is_quote_quantity
                        Some(command.command_id),
                    );

                    dispatch_state.try_send_order_update(&emitter, updated_event, updated_event.ts_event)?;

                    if let Some(identity) = identity.as_mut() {
                        identity.quantity = quantity;
                        identity.price = Some(price);
                    }
                }
                Err(e) => {
                    let failure = e.downcast_ref::<BinanceFuturesHttpError>().map_or_else(
                        || CommandFailure::Ambiguous(e.to_string()),
                        classify_futures_http_failure,
                    );

                    match failure {
                        CommandFailure::Ambiguous(reason) => {
                            log::warn!(
                                "Ambiguous modify failure for {}, awaiting reconciliation: {reason}",
                                command.client_order_id
                            );
                        }
                        CommandFailure::NotSent(reason) => {
                            let ts_now = clock.get_time_ns();

                            let rejected = OrderModifyDenied::new(
                                trader_id,
                                command.strategy_id,
                                command.instrument_id,
                                command.client_order_id,
                                format!("modify-order-error: {}", sanitize_reason(&reason)).into(),
                                UUID4::new(),
                                ts_now,
                                ts_now,
                                command.venue_order_id,
                                Some(account_id),
                                Some(command.command_id),
                            );

                            emitter.send_order_event(OrderEventAny::ModifyDenied(rejected));
                        }
                        CommandFailure::VenueRejected(reason) => {
                            let ts_now = clock.get_time_ns();

                            let rejected = OrderModifyRejected::new(
                                trader_id,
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
                                Some(command.command_id),
                            );

                            emitter.send_order_event(OrderEventAny::ModifyRejected(rejected));
                        }
                    }

                    anyhow::bail!("Modify order failed: {e}");
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        self.cancel_order_internal(&cmd);
        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        if cmd.order_side.is_some() {
            return self.cancel_all_orders_for_side(&cmd);
        }

        let http_client = self.http_client.clone();
        let instrument_id = cmd.instrument_id;

        let orders: Vec<_> = self
            .core
            .cache()
            .orders_refs(
                Some(&self.core.venue),
                Some(&instrument_id),
                None,
                Some(&self.core.account_id),
                None,
            )
            .into_iter()
            .filter(|order| self.owns_order(order) && (order.is_open() || order.is_inflight()))
            .map(|order| CancelTarget::from(&*order))
            .collect();

        self.dispatch_state.register_cancels(orders.iter().copied());

        // USD-M Futures WS Trading API does not expose an openOrders.cancelAll
        // method, so regular and algo cancel-all both go through HTTP.
        self.spawn_task("cancel_all_orders", async move {
            match http_client.cancel_all_orders(instrument_id).await {
                Ok(_) => {
                    log::debug!("Cancel all regular orders request accepted for {instrument_id}");
                }
                Err(e) => {
                    log::error!("Failed to cancel all regular orders for {instrument_id}: {e}");
                }
            }

            match http_client.cancel_all_algo_orders(instrument_id).await {
                Ok(()) => {
                    log::debug!("Cancel all algo orders request accepted for {instrument_id}");
                }
                Err(e) => {
                    log::error!("Failed to cancel all algo orders for {instrument_id}: {e}");
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, mut cmd: BatchCancelOrders) -> anyhow::Result<()> {
        const BATCH_SIZE: usize = 10;

        cmd.cancels
            .retain(|cancel| !self.deny_conflicting_cancel(cancel, cancel.venue_order_id));

        if cmd.cancels.is_empty() {
            return Ok(());
        }

        let http_client = self.http_client.clone();
        let command = cmd;

        let emitter = self.emitter.clone();
        let trader_id = self.core.trader_id;
        let account_id = self.core.account_id;
        let clock = self.clock;
        let cancels_unresolved = self.dispatch_state.cancels_unresolved.clone();

        self.dispatch_state
            .register_cancels(command.cancels.iter().map(|cancel| CancelTarget {
                client_order_id: cancel.client_order_id,
                instrument_id: command.instrument_id,
                venue_order_id: cancel.venue_order_id,
            }));

        self.spawn_task("batch_cancel_orders", async move {
            let symbol = format_binance_symbol(&command.instrument_id);
            for chunk in command.cancels.chunks(BATCH_SIZE) {
                let mut order_id_batch = Vec::new();
                let mut client_order_id_batch = Vec::new();

                for cancel in chunk {
                    if let Some(venue_order_id) = cancel.venue_order_id {
                        let order_id = venue_order_id.inner().parse::<i64>().unwrap_or(0);
                        if order_id != 0 {
                            order_id_batch.push((
                                BatchCancelItem::by_order_id(symbol.clone(), order_id),
                                cancel.clone(),
                            ));
                            continue;
                        }
                    }

                    client_order_id_batch.push((
                        BatchCancelItem::by_client_order_id(
                            symbol.clone(),
                            encode_broker_id(
                                &cancel.client_order_id,
                                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
                            ),
                        ),
                        cancel.clone(),
                    ));
                }

                for batch in [order_id_batch, client_order_id_batch] {
                    if batch.is_empty() {
                        continue;
                    }

                    let batch_len = batch.len();
                    let (batch_items, batch_cancels): (Vec<_>, Vec<_>) =
                        batch.into_iter().unzip();

                    match http_client.batch_cancel_orders(&batch_items).await {
                        Ok(results) => {
                            for (cancel, result) in batch_cancels.iter().zip(results.iter()) {
                                match result {
                                    BatchOrderResult::Success(response) => {
                                        cancels_unresolved.remove(&cancel.client_order_id);
                                        let venue_order_id =
                                            VenueOrderId::new(response.order_id.to_string());

                                        let canceled_event = OrderCanceled::new(
                                            trader_id,
                                            cancel.strategy_id,
                                            cancel.instrument_id,
                                            cancel.client_order_id,
                                            UUID4::new(),
                                            cancel.ts_init,
                                            clock.get_time_ns(),
                                            false,
                                            Some(venue_order_id),
                                            Some(account_id),
                                            None,
                                            Some(cancel.command_id),
                                        );

                                        emitter.send_order_event(OrderEventAny::Canceled(
                                            canceled_event,
                                        ));
                                    }
                                    BatchOrderResult::Error(error) => {
                                        let reason = format!("batch-cancel-error: code={}, msg={}", error.code, error.msg);
                                        let reason = match classify_futures_batch_failure(error, reason) {
                                            CommandFailure::Ambiguous(reason) => {
                                                log::warn!("Ambiguous batch cancel for {}: {reason}", cancel.client_order_id);
                                                continue;
                                            }
                                            CommandFailure::NotSent(reason) => {

                                                let denied = OrderCancelDenied::new(
                                                    trader_id,
                                                    cancel.strategy_id,
                                                    cancel.instrument_id,
                                                    cancel.client_order_id,
                                                    reason.into(),
                                                    UUID4::new(),
                                                    clock.get_time_ns(),
                                                    cancel.ts_init,
                                                    cancel.venue_order_id,
                                                    Some(account_id),
                                                    Some(cancel.command_id),
                                                );

                                                emitter.send_order_event(OrderEventAny::CancelDenied(denied));
                                                continue;
                                            }
                                            CommandFailure::VenueRejected(reason) => reason,
                                        };


                                        let rejected = OrderCancelRejected::new(
                                            trader_id,
                                            cancel.strategy_id,
                                            cancel.instrument_id,
                                            cancel.client_order_id,
                                            reason.into(),
                                            UUID4::new(),
                                            clock.get_time_ns(),
                                            cancel.ts_init,
                                            false,
                                            cancel.venue_order_id,
                                            Some(account_id),
                                            Some(cancel.command_id),
                                        );

                                        emitter.send_order_event(OrderEventAny::CancelRejected(
                                            rejected,
                                        ));
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            match classify_futures_http_failure(&e) {
                                CommandFailure::NotSent(reason) => {
                                    for cancel in &batch_cancels {
                                        let ts_now = clock.get_time_ns();

                                        let rejected = OrderCancelDenied::new(
                                            trader_id,
                                            cancel.strategy_id,
                                            cancel.instrument_id,
                                            cancel.client_order_id,
                                            format!("batch-cancel-error: {}", sanitize_reason(&reason)).into(),
                                            UUID4::new(),
                                            ts_now,
                                            ts_now,
                                            cancel.venue_order_id,
                                            Some(account_id),
                                            Some(cancel.command_id),
                                        );

                                        emitter.send_order_event(OrderEventAny::CancelDenied(
                                            rejected,
                                        ));
                                    }
                                }
                                CommandFailure::VenueRejected(reason)
                                | CommandFailure::Ambiguous(reason) => {
                                    log::warn!(
                                        "Batch cancel request failure for {batch_len} orders, awaiting reconciliation: {reason}",
                                    );
                                }
                            }
                        }
                    }
                }
            }

            Ok(())
        });

        Ok(())
    }
}

impl BinanceFuturesExecutionClient {
    fn prepare_order_list(
        &self,
        cmd: &SubmitOrderList,
        orders: &[OrderAny],
    ) -> Result<(Vec<BatchOrderItem>, Vec<Option<PositionId>>), String> {
        if let Some(order) = orders.iter().find(|order| order.is_closed()) {
            return Err(format!(
                "Cannot submit closed order {}",
                order.client_order_id()
            ));
        }

        if cmd
            .params
            .as_ref()
            .and_then(|params| params.get_bool("rpi"))
            .unwrap_or(false)
        {
            return Err(
                "rpi is only supported for individual Binance Futures order submission".to_string(),
            );
        }

        let close_position = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_bool(PARAMS_CLOSE_POSITION))
            .unwrap_or(false);
        let price_match = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_str("price_match"))
            .map(BinancePriceMatch::from_param)
            .transpose()
            .map_err(|e| e.to_string())?;
        let batch_items = build_futures_order_list_batch(
            orders,
            self.is_hedge_mode(),
            close_position,
            price_match,
            self.product_type,
            self.config.use_gtd,
            self.clock.get_time_ns(),
        )?;

        let venue_position_ids = orders
            .iter()
            .map(|order| {
                resolve_order_position_identity(
                    self.is_hedge_mode(),
                    self.config.use_position_ids,
                    order,
                )
                .map(|(_, venue_position_id)| venue_position_id)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|reason| reason.to_string())?;

        for id in &venue_position_ids {
            validate_submit_position_id(cmd.position_id, *id)
                .map_err(|reason| reason.to_string())?;
        }

        Ok((batch_items, venue_position_ids))
    }

    async fn unresolved_cancellations(&self) -> Vec<ClientOrderId> {
        let (orders, mut unresolved) = {
            let cache = self.core.cache();
            let cancels = self.dispatch_state.cancels_unresolved.load();
            let mut orders: Vec<_> = cancels
                .iter()
                .filter_map(|id| cache.order_owned(id))
                .collect();
            orders.extend(
                cache
                    .orders_refs(
                        Some(&self.core.venue),
                        None,
                        None,
                        Some(&self.core.account_id),
                        None,
                    )
                    .into_iter()
                    .filter(|order| {
                        self.owns_order(order)
                            && order.is_pending_cancel()
                            && !cancels.contains(&order.client_order_id())
                    })
                    .map(|order| order.cloned()),
            );

            let unresolved: Vec<_> = cancels
                .iter()
                .filter(|id| !cache.order_exists(id))
                .copied()
                .collect();
            (orders, unresolved)
        };

        // Shutdown permits bounded status reads to distinguish terminal orders from unknown outcomes
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);

        for order in orders {
            let client_order_id = order.client_order_id();
            if order.is_closed() {
                // Reconciliation can infer a terminal state without a terminal venue report
                let terminal_reconciliation =
                    order.events().iter().rev().find_map(|event| match event {
                        OrderEventAny::Canceled(event) => Some(event.reconciliation),
                        OrderEventAny::Rejected(event) => Some(event.reconciliation),
                        _ => None,
                    });

                if !matches!(
                    order.status(),
                    OrderStatus::Canceled | OrderStatus::Rejected
                ) || terminal_reconciliation != Some(true)
                {
                    continue;
                }
            }

            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                self.clock.get_time_ns(),
                Some(order.instrument_id()),
                Some(client_order_id),
                order.venue_order_id(),
                None,
                None,
                None,
            );

            let confirmed = matches!(
                tokio::time::timeout_at(deadline, self.generate_order_status_report(&command)).await,
                Ok(Ok(Some(report))) if report.order_status.is_closed()
                    && report.client_order_id == Some(client_order_id)
            );

            if !confirmed {
                unresolved.push(client_order_id);
            }
        }

        unresolved.sort();
        unresolved
    }

    fn owns_order(&self, order: &OrderAny) -> bool {
        !order.strategy_id().is_external()
            && self.core.cache().client_id(&order.client_order_id()) == Some(&self.core.client_id)
    }
}

impl BinanceFuturesExecutionClient {
    fn fill_order_candidates(&self, cmd: &GenerateFillReports) -> FillOrderCandidates {
        let Some(instrument_id) = cmd.instrument_id else {
            return FillOrderCandidates::default();
        };

        let cache = self.core.cache();

        let pending: Vec<_> = cache
            .orders_inflight_refs(
                None,
                Some(&instrument_id),
                None,
                Some(&self.core.account_id),
                None,
            )
            .into_iter()
            .filter(|order| {
                order.venue_order_id().is_none() || order.status() == OrderStatus::Submitted
            })
            .chain(
                cache
                    .orders_open_refs(
                        None,
                        Some(&instrument_id),
                        None,
                        Some(&self.core.account_id),
                        None,
                    )
                    .into_iter()
                    .filter(|order| {
                        order.venue_order_id().is_some()
                            && (is_algo_order_type(order.order_type()) || order.is_reduce_only())
                    }),
            )
            .chain(
                self.dispatch_state
                    .terminal_orders_pending_qty(instrument_id)
                    .into_iter()
                    .filter_map(|id| cache.order_ref(&id))
                    .filter(|order| {
                        order.is_closed()
                            && order.account_id() == Some(self.core.account_id)
                            && order.instrument_id() == instrument_id
                            && is_algo_order_type(order.order_type())
                    }),
            )
            .filter(|order| {
                cache
                    .client_id(&order.client_order_id())
                    .is_none_or(|id| *id == self.core.client_id)
            })
            .map(|order| FillOrderCandidate {
                client_order_id: order.client_order_id(),
                side: order.order_side(),
                lookup: BinanceFuturesAlgoLookup::for_fill(&order, &self.dispatch_state),
                // A child update can precede acceptance, and a partial fill sets ts_accepted
                prefer_algo: order.venue_order_id().is_some()
                    && order.ts_accepted().is_some()
                    && order.filled_qty().is_zero(),
                requires_quantity: requires_fill_quantity(&order, &self.dispatch_state),
            })
            .collect();

        if pending.is_empty() {
            return FillOrderCandidates::default();
        }

        let bound = cache
            .iter_client_order_ids(
                None,
                Some(&instrument_id),
                None,
                Some(&self.core.account_id),
            )
            // Binding alone does not confirm acceptance or the matching-engine close size
            .filter(|id| {
                cache.order(id).is_none_or(|order| {
                    !requires_fill_order_check(&order, &self.dispatch_state)
                        && !unconfirmed_algo_order(&order, &self.dispatch_state)
                })
            })
            .filter_map(|id| cache.venue_order_id(&id).copied())
            .collect();

        FillOrderCandidates { pending, bound }
    }

    fn recovery_report_client(&self) -> FuturesReportClient {
        let mut client = self.report_client();
        // Compare the venue's hedge sides before omitting position IDs from public reports
        if !client.config.use_position_ids {
            Arc::make_mut(&mut client.config).use_position_ids = true;
        }

        client
    }

    fn report_client(&self) -> FuturesReportClient {
        FuturesReportClient {
            clock: self.clock,
            account_id: self.core.account_id,
            http_client: self.http_client.clone(),
            config: Arc::clone(&self.config),
            product_type: self.product_type,
        }
    }
}

pub(crate) struct FuturesReportClient {
    clock: &'static AtomicTime,
    account_id: AccountId,
    pub(super) http_client: BinanceFuturesHttpClient,
    config: Arc<BinanceExecutionClientConfig>,
    product_type: BinanceProductType,
}

impl FuturesReportClient {
    async fn collect_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
        algo_lookup: BinanceFuturesAlgoLookup,
        state: &WsDispatchState,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let Some(instrument_id) = cmd.instrument_id else {
            log::warn!("generate_order_status_report requires instrument_id: {cmd}");
            return Ok(None);
        };

        let Some(instrument) = self.http_client.instrument_reconciliation(&instrument_id) else {
            if self.config.instrument_provider.excludes(instrument_id) {
                log::debug!(
                    "Dropping out-of-scope historical Binance Futures order for instrument {instrument_id}"
                );
                return Ok(None);
            }

            anyhow::bail!(
                "Binance Futures order request has unresolved instrument {instrument_id}"
            );
        };

        let params = order_query_params(instrument_id, cmd.client_order_id, cmd.venue_order_id)?;

        self.request_order_status(
            &instrument,
            params,
            cmd.client_order_id,
            cmd.venue_order_id,
            algo_lookup,
            None,
        )
        .await
        .map(|result| {
            result.map(|(report, algo)| {
                let parent = algo.map(|order| VenueOrderId::new(order.algo_id.to_string()));
                state.cleanup_unfilled_algo_order(cmd.client_order_id, parent, &report);
                report
            })
        })
    }

    pub(super) async fn request_stream_order(
        &self,
        instrument_id: InstrumentId,
        id: ClientOrderId,
        order_type: OrderType,
        unkeyed_filled_qty: Option<Quantity>,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<VenueOrderId>)>> {
        let instrument = self
            .http_client
            .instrument_reconciliation(&instrument_id)
            .with_context(|| format!("Missing Binance Futures instrument {instrument_id}"))?;

        let lookup = if is_algo_order_type(order_type) {
            BinanceFuturesAlgoLookup::AlgoId
        } else {
            BinanceFuturesAlgoLookup::Skip
        };

        let params = order_query_params(instrument_id, Some(id), None)?;

        let Some((report, algo)) = self
            .request_order_status(
                &instrument,
                params,
                Some(id),
                None,
                lookup,
                unkeyed_filled_qty,
            )
            .await?
        else {
            return Ok(None);
        };

        if algo.as_ref().is_some_and(awaiting_algo_child) {
            return Ok(None);
        }

        anyhow::ensure!(
            report.client_order_id == Some(id),
            "Binance Futures order does not match {id}"
        );
        Ok(Some((
            report,
            algo.map(|order| VenueOrderId::new(order.algo_id.to_string())),
        )))
    }

    async fn request_order_status(
        &self,
        instrument: &InstrumentAny,
        params: BinanceOrderQueryParams,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        algo_lookup: BinanceFuturesAlgoLookup,
        unkeyed_filled_qty: Option<Quantity>,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<BinanceFuturesAlgoOrder>)>> {
        let instrument_id = instrument.id();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let ts_init = self.clock.get_time_ns();

        let algo_venue_order_id = if algo_lookup == BinanceFuturesAlgoLookup::AlgoId {
            venue_order_id
        } else {
            match self.http_client.query_order(&params).await {
                // A triggered child can also match the parent's client ID on the regular endpoint
                Ok(order)
                    if matches!(
                        algo_lookup,
                        BinanceFuturesAlgoLookup::ClientAlgoId(Some(id))
                            | BinanceFuturesAlgoLookup::ChildId(id)
                            if id.as_str() != order.order_id.to_string()
                    ) =>
                {
                    None
                }
                Ok(order) => {
                    anyhow::ensure!(
                        order.symbol.as_str() == format_binance_symbol(&instrument_id),
                        "Binance Futures order symbol mismatch"
                    );
                    let report = order.to_order_status_report(
                        self.account_id,
                        instrument_id,
                        price_precision,
                        size_precision,
                        self.config.treat_expired_as_canceled,
                        ts_init,
                    )?;
                    validate_report_quantity(&report)?;
                    let venue_position_id = order_report_position_id(
                        &report,
                        order.position_side,
                        self.config.use_position_ids,
                        unkeyed_filled_qty,
                    )?;
                    let mut report = with_reduce_only_limit(
                        report,
                        self.product_type,
                        order.reduce_only == Some(true),
                        order.position_side,
                    );

                    if let Some(id) = client_order_id
                        && venue_order_id == Some(report.venue_order_id)
                        && report.client_order_id != Some(id)
                    {
                        self.resolve_child_client_order_id(&mut report, &order, id, algo_lookup)
                            .await?;
                    }

                    return Ok(Some((
                        with_venue_position_id(report, venue_position_id),
                        None,
                    )));
                }
                Err(BinanceFuturesHttpError::BinanceError { code: -2013, .. }) => {
                    if algo_lookup == BinanceFuturesAlgoLookup::Skip {
                        return Ok(None);
                    }

                    // Only an explicit ID-kind hint makes a venue ID safe for Algo Service lookup
                    None
                }
                Err(e) => return Err(e.into()),
            }
        };

        let Some(result) = self
            .http_client
            .query_algo_order_with_history(instrument_id, client_order_id, algo_venue_order_id)
            .await?
        else {
            return Ok(None);
        };

        let (report, complete) =
            self.algo_order_report(&result, instrument, ts_init, unkeyed_filled_qty)?;
        validate_algo_execution(&result.algo, &report, result.actual.as_ref(), complete)?;
        validate_report_quantity(&report)?;

        Ok(Some((report, Some(result.algo))))
    }

    async fn resolve_child_client_order_id(
        &self,
        report: &mut OrderStatusReport,
        actual: &BinanceFuturesOrder,
        id: ClientOrderId,
        lookup: BinanceFuturesAlgoLookup,
    ) -> anyhow::Result<()> {
        match lookup {
            BinanceFuturesAlgoLookup::ChildId(_) => {}
            BinanceFuturesAlgoLookup::ClientAlgoId(Some(_)) => {
                // A first acknowledgment can carry a child ID or a colliding parent ID
                let parent = self.http_client.query_algo_order(id).await?;
                anyhow::ensure!(
                    parent.validate_actual_order(actual).is_ok()
                        && decode_client_order_id(
                            &parent.client_algo_id,
                            BINANCE_NAUTILUS_FUTURES_BROKER_ID
                        )? == id,
                    "Binance Futures child order does not match its conditional order"
                );
            }
            _ => return Ok(()),
        }

        report.client_order_id = Some(id);
        Ok(())
    }

    fn algo_order_report(
        &self,
        result: &BinanceFuturesAlgoOrderQueryResult,
        instrument: &InstrumentAny,
        ts_init: UnixNanos,
        unkeyed_filled_qty: Option<Quantity>,
    ) -> anyhow::Result<(OrderStatusReport, bool)> {
        anyhow::ensure!(
            result.algo.symbol.as_str() == format_binance_symbol(&instrument.id()),
            "Binance Futures conditional order symbol mismatch"
        );
        create_algo_order_status_report_with_coverage(
            result,
            self.account_id,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            self.config.treat_expired_as_canceled,
            self.config.use_position_ids,
            ts_init,
            unkeyed_filled_qty,
        )
    }

    async fn collect_order_history(
        &self,
        instrument: &InstrumentAny,
        start: UnixNanos,
        end: UnixNanos,
        deferred_algos: Vec<BinanceFuturesAlgoOrder>,
    ) -> CollectedOrderHistory {
        let instrument_id = instrument.id();
        let mut history = self
            .http_client
            .query_order_history(instrument_id, start, end)
            .await;
        let mut complete = history.complete;
        let symbol = format_binance_symbol(&instrument_id);

        let mut reports = IndexMap::new();
        let mut algo_order_ids = AHashMap::new();

        for order in history.orders.values() {
            match self.historical_order_report(order, instrument, end) {
                Ok(report) => {
                    reports.insert(report.venue_order_id, report);
                }
                Err(e) => {
                    log::warn!(
                        "Failed to report Binance Futures order {} for {instrument_id}: {e}",
                        order.order_id,
                    );
                    complete = false;
                }
            }
        }

        // A parent created before the lookback can still identify a child filled within it
        for algo in deferred_algos.into_iter().filter(|algo| {
            algo.actual_order_id
                .as_deref()
                .and_then(|id| id.parse::<i64>().ok())
                .is_some_and(|id| history.orders.contains_key(&id))
        }) {
            if history
                .algo_orders
                .get(&algo.algo_id)
                .and_then(|order| order.actual_order_id.as_deref())
                .is_none_or(str::is_empty)
            {
                history.algo_orders.insert(algo.algo_id, algo);
            }
        }

        for algo in history.algo_orders.into_values() {
            let algo_id = algo.algo_id;

            match self
                .historical_algo_order_report(algo, &history.orders, instrument, &symbol, end)
                .await
            {
                Ok((report, report_complete)) => {
                    complete &= report_complete;

                    let Some(report) = report else {
                        continue;
                    };

                    let id = report.venue_order_id;

                    if report_complete {
                        let algo_order_id = VenueOrderId::new(algo_id.to_string());
                        algo_order_ids.insert(id, algo_order_id);
                        reports.insert(id, report);
                    } else {
                        reports.entry(id).or_insert(report);
                    }
                }
                Err(e) => {
                    log::warn!(
                        "Failed to report Binance Futures algo order {algo_id} for {instrument_id}: {e}"
                    );
                    complete = false;
                }
            }
        }

        CollectedOrderHistory {
            reports: reports.into_values().collect(),
            algo_order_ids,
            complete,
        }
    }

    fn historical_order_report(
        &self,
        order: &BinanceFuturesOrder,
        instrument: &InstrumentAny,
        cutoff: UnixNanos,
    ) -> anyhow::Result<OrderStatusReport> {
        let report = order.to_order_status_report(
            self.account_id,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            self.config.treat_expired_as_canceled,
            cutoff,
        )?;
        let venue_position_id = make_venue_position_id(
            self.config.use_position_ids,
            instrument.id(),
            order.position_side,
        )?;
        Ok(with_venue_position_id(report, venue_position_id))
    }

    async fn historical_algo_order_report(
        &self,
        algo: BinanceFuturesAlgoOrder,
        orders: &IndexMap<i64, BinanceFuturesOrder>,
        instrument: &InstrumentAny,
        symbol: &str,
        cutoff: UnixNanos,
    ) -> anyhow::Result<(Option<OrderStatusReport>, bool)> {
        let mut complete = true;

        let actual = if let Some(id) = algo.actual_order_id.as_deref().filter(|id| !id.is_empty()) {
            let id = id.parse::<i64>().context("invalid algo actual order ID")?;
            if let Some(order) = orders.get(&id) {
                Some(order.clone())
            } else {
                let params = BinanceOrderQueryParamsBuilder::default()
                    .symbol(symbol)
                    .order_id(id)
                    .build()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;

                match self.http_client.query_order(&params).await {
                    Ok(order) => Some(order),
                    Err(BinanceFuturesHttpError::BinanceError {
                        code: BINANCE_NO_SUCH_ORDER_CODE,
                        ..
                    }) => {
                        complete = algo.executed_qty.is_some();
                        None
                    }
                    Err(e) => {
                        log::warn!(
                            "Failed to read Binance Futures order {id} for {}: {e}",
                            instrument.id()
                        );
                        complete = false;
                        None
                    }
                }
            }
        } else {
            None
        };

        if !complete && actual.is_none() && algo.executed_qty.is_none() {
            return Ok((None, false));
        }

        let end_ms = cutoff.as_i64() / NANOSECONDS_IN_MILLISECOND as i64;

        if actual.as_ref().is_some_and(|order| {
            order
                .update_time
                .or(order.time)
                .is_some_and(|time| time > end_ms)
        }) {
            return Ok((None, false));
        }

        let result = BinanceFuturesAlgoOrderQueryResult { algo, actual };
        let (report, conversion_complete) = create_algo_order_status_report_with_coverage(
            &result,
            self.account_id,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            self.config.treat_expired_as_canceled,
            self.config.use_position_ids,
            cutoff,
            None,
        )?;
        Ok((Some(report), complete && conversion_complete))
    }

    async fn collect_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let ts_init = self.clock.get_time_ns();

        let mut reports = Vec::new();

        if let Some(instrument_id) = cmd.instrument_id
            && self
                .http_client
                .instrument_reconciliation(&instrument_id)
                .is_none()
        {
            if self.config.instrument_provider.excludes(instrument_id) {
                log::debug!(
                    "Dropping out-of-scope Binance Futures order request for instrument {instrument_id}"
                );
                return Ok(reports);
            }

            log::warn!(
                "Dropping historical Binance Futures orders for unresolved instrument {instrument_id}"
            );
            return Ok(reports);
        }

        if let Some(instrument_id) = cmd.instrument_id {
            let Some(instrument) = self.http_client.instrument_reconciliation(&instrument_id)
            else {
                if self.config.instrument_provider.excludes(instrument_id) {
                    log::debug!(
                        "Dropping out-of-scope historical Binance Futures orders for instrument {instrument_id}"
                    );
                } else {
                    log::warn!(
                        "Dropping historical Binance Futures orders for unresolved instrument {instrument_id}"
                    );
                }

                return Ok(reports);
            };

            let symbol = format_binance_symbol(&instrument_id);
            let start_time = cmd
                .start
                .map(|t| t.as_i64() / NANOSECONDS_IN_MILLISECOND as i64);
            let end_time = cmd
                .end
                .map(|t| t.as_i64() / NANOSECONDS_IN_MILLISECOND as i64);

            let mut builder = BinanceAllOrdersParamsBuilder::default();
            builder.symbol(symbol);
            if let Some(st) = start_time {
                builder.start_time(st);
            }

            if let Some(et) = end_time {
                builder.end_time(et);
            }

            let params = builder.build().map_err(|e| anyhow::anyhow!("{e}"))?;

            let orders = self.http_client.query_all_orders(&params).await?;
            for order in orders {
                let report = order.to_order_status_report(
                    self.account_id,
                    instrument.id(),
                    instrument.price_precision(),
                    instrument.size_precision(),
                    self.config.treat_expired_as_canceled,
                    ts_init,
                )?;
                let venue_position_id = make_venue_position_id(
                    self.config.use_position_ids,
                    instrument.id(),
                    order.position_side,
                )?;
                let report = with_reduce_only_limit(
                    report,
                    self.product_type,
                    order.reduce_only == Some(true),
                    order.position_side,
                );
                reports.push(with_venue_position_id(report, venue_position_id));
            }
        }

        crate::common::execution::log_report_receipt(
            reports.len(),
            "OrderStatusReport",
            cmd.log_receipt_level,
        );
        Ok(reports)
    }

    async fn collect_open_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<CollectedOpenOrderReports> {
        let ts_init = self.clock.get_time_ns();
        let (orders, _) = self.collect_open_orders(cmd.instrument_id, ts_init).await?;
        let positions = if orders.iter().any(|report| {
            report.quantity_free_close_position_side.is_some()
                && !report.report.quantity.is_positive()
        }) {
            let command = GeneratePositionStatusReportsBuilder::default()
                .log_receipt_level(cmd.log_receipt_level)
                .ts_init(ts_init)
                .instrument_id(cmd.instrument_id)
                .build()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Some(self.collect_position_status_reports(&command).await?)
        } else {
            None
        };

        Ok(CollectedOpenOrderReports { orders, positions })
    }

    async fn collect_open_orders(
        &self,
        instrument_id: Option<InstrumentId>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<(
        Vec<OpenOrderStatusReport>,
        AHashMap<InstrumentId, Vec<BinanceFuturesAlgoOrder>>,
    )> {
        if let Some(instrument_id) = instrument_id
            && self
                .http_client
                .instrument_reconciliation(&instrument_id)
                .is_none()
        {
            if self.config.instrument_provider.excludes(instrument_id) {
                log::debug!(
                    "Dropping out-of-scope Binance Futures order request for instrument {instrument_id}"
                );
                return Ok(Default::default());
            }

            anyhow::bail!(
                "Binance Futures open order request has unresolved instrument {instrument_id}"
            );
        }

        let params = BinanceOpenOrdersParams {
            symbol: instrument_id.map(|id| format_binance_symbol(&id)),
            recv_window: None,
        };

        let (orders, algo_orders) = tokio::try_join!(
            self.http_client.query_open_orders(&params),
            self.http_client.query_open_algo_orders(instrument_id),
        )?;
        let mut instruments = AHashMap::new();
        let mut reports = Vec::with_capacity(orders.len() + algo_orders.len());
        let mut deferred_algos = AHashMap::<InstrumentId, Vec<_>>::new();
        let mut children = AHashMap::new();

        for order in &orders {
            let instrument_id = instrument_id
                .unwrap_or_else(|| format_instrument_id(&order.symbol, self.product_type));

            let Some(instrument) = self.report_instrument(&mut instruments, instrument_id) else {
                if self.config.instrument_provider.excludes(instrument_id) {
                    log::debug!(
                        "Dropping out-of-scope Binance Futures open order for instrument {instrument_id}"
                    );
                    continue;
                }

                anyhow::bail!(
                    "Binance Futures open order has unresolved instrument {instrument_id}"
                );
            };

            let report = order.to_order_status_report(
                self.account_id,
                instrument.id(),
                instrument.price_precision(),
                instrument.size_precision(),
                self.config.treat_expired_as_canceled,
                ts_init,
            )?;
            let venue_position_id = make_venue_position_id(
                self.config.use_position_ids,
                instrument.id(),
                order.position_side,
            )?;
            let report = with_reduce_only_limit(
                report,
                self.product_type,
                order.reduce_only == Some(true),
                order.position_side,
            );
            children.insert((order.symbol, order.order_id), (reports.len(), order));
            reports.push(OpenOrderStatusReport {
                report: with_venue_position_id(report, venue_position_id),
                quantity_free_close_position_side: None,
            });
        }

        for algo_order in algo_orders {
            let instrument_id = instrument_id
                .unwrap_or_else(|| format_instrument_id(&algo_order.symbol, self.product_type));

            let Some(instrument) = self.report_instrument(&mut instruments, instrument_id) else {
                if self.config.instrument_provider.excludes(instrument_id) {
                    log::debug!(
                        "Dropping out-of-scope Binance Futures open algo order for instrument {instrument_id}"
                    );
                    continue;
                }

                anyhow::bail!(
                    "Binance Futures open algo order has unresolved instrument {instrument_id}"
                );
            };

            let child = algo_order
                .actual_order_id
                .as_deref()
                .and_then(|id| id.parse::<i64>().ok())
                .and_then(|id| children.get(&(algo_order.symbol, id)).copied());

            if let Some((index, actual)) = child {
                let mut linked = algo_order.to_order_status_report_with_actual(
                    actual,
                    self.account_id,
                    instrument.id(),
                    instrument.price_precision(),
                    instrument.size_precision(),
                    self.config.treat_expired_as_canceled,
                    ts_init,
                )?;
                validate_algo_execution(&algo_order, &linked, Some(actual), true)?;
                validate_report_quantity(&linked)?;
                let child = &mut reports[index].report;
                linked.venue_position_id = child.venue_position_id;
                linked.reduce_only |= child.reduce_only;
                *child = linked;
                continue;
            }

            let report = algo_order.to_order_status_report(
                self.account_id,
                instrument.id(),
                instrument.price_precision(),
                instrument.size_precision(),
                ts_init,
            )?;

            match validate_algo_execution(&algo_order, &report, None, false) {
                Err(e) if report.order_status.is_closed() => {
                    log::warn!(
                        "Deferring closed conditional order {}: {e}",
                        algo_order.algo_id
                    );
                    deferred_algos
                        .entry(instrument_id)
                        .or_default()
                        .push(algo_order);
                    continue;
                }
                result => result?,
            }

            let venue_position_id = make_venue_position_id(
                self.config.use_position_ids,
                instrument.id(),
                algo_order.position_side,
            )?;
            reports.push(OpenOrderStatusReport {
                report: with_venue_position_id(report, venue_position_id),
                quantity_free_close_position_side: quantity_free_close_position_side(&algo_order),
            });
        }

        Ok((reports, deferred_algos))
    }

    pub(super) async fn collect_order_fills(
        &self,
        instrument: &InstrumentAny,
        report: &OrderStatusReport,
        cached: Option<&OrderAny>,
        command_id: UUID4,
    ) -> anyhow::Result<Vec<FillReport>> {
        // A pending cancel prevents reconciliation from applying the upsize before these fills
        if let Some(order) = cached
            && order.order_type() == OrderType::Limit
            && order.is_pending_cancel()
            && !order.has_pending_update_command()
            && !order.has_pending_quantity_upsizes()
            && report.order_status.is_open()
            && report.quantity > order.quantity()
            && report.filled_qty >= order.quantity()
        {
            anyhow::bail!(
                "Binance Futures order {} awaits cancel reconciliation",
                report.venue_order_id
            );
        }

        let command = GenerateFillReports::new(
            UUID4::new(),
            self.clock.get_time_ns(),
            Some(report.instrument_id),
            Some(report.venue_order_id),
            None,
            None,
            None,
            Some(command_id),
            Some(command_id),
        );

        let (fills, _) = self
            .collect_fill_history(&command, instrument, None)
            .await?;
        let executed = recovered_fill_quantity(cached, fills.iter());
        // Trades ahead of a LIMIT report can reflect an amendment missing from that report
        anyhow::ensure!(
            executed <= report.quantity.as_decimal()
                && (executed == report.filled_qty.as_decimal()
                    || (executed > report.filled_qty.as_decimal()
                        && report.order_status.is_open()
                        && report.order_type != OrderType::Limit))
                && fills.iter().all(|fill| fill_matches_order(fill, report)),
            "Binance Futures trades do not cover the queried order {}",
            report.venue_order_id
        );
        Ok(fills)
    }

    async fn collect_fill_reports(
        &self,
        cmd: GenerateFillReports,
        candidates: Option<FillOrderCandidates>,
    ) -> anyhow::Result<CollectedFillReports> {
        let Some(instrument_id) = cmd.instrument_id else {
            log::warn!("generate_fill_reports requires instrument_id for Binance Futures");
            return Ok(CollectedFillReports::default());
        };

        if instrument_id.venue == *BINANCE_VENUE
            && !self.config.instrument_provider.excludes(instrument_id)
        {
            if let Some(instrument) = self.http_client.instrument_reconciliation(&instrument_id) {
                let (reports, _) = self.collect_fill_history(&cmd, &instrument, None).await?;

                let mut collected = CollectedFillReports {
                    reports,
                    ..Default::default()
                };

                if let Some(candidates) = candidates {
                    collected.reports.retain(|report| {
                        cmd.start.is_none_or(|start| report.ts_event >= start)
                            && cmd.end.is_none_or(|end| report.ts_event <= end)
                    });

                    if !candidates.pending.is_empty() && !collected.reports.is_empty() {
                        self.resolve_fill_order_ids(&instrument, candidates, &mut collected)
                            .await?;
                    }
                }

                return Ok(collected);
            }

            anyhow::ensure!(
                self.excludes_unresolved_fill_instrument(instrument_id)?,
                "Binance Futures fill report request has unresolved instrument {instrument_id}"
            );
        }

        log::debug!(
            "Dropping out-of-scope historical Binance Futures fills for instrument {instrument_id}"
        );
        Ok(CollectedFillReports::default())
    }

    async fn request_fill_order(
        &self,
        instrument: &InstrumentAny,
        candidate: &FillOrderCandidate,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<BinanceFuturesAlgoOrder>)>> {
        let request = |algo: bool| async move {
            if algo {
                return self.request_algo_fill_order(instrument, candidate).await;
            }

            self.request_regular_fill_order(instrument, candidate).await
        };

        let BinanceFuturesAlgoLookup::ClientAlgoId(venue_id) = candidate.lookup else {
            return request(false).await;
        };

        // Give a stalled lookup half the remaining budget before trying the other endpoint.
        // Keep the first request alive in case only that endpoint knows the order.
        let mut preferred = Box::pin(request(candidate.prefer_algo));
        let now = tokio::time::Instant::now();
        let fallback = now + deadline.saturating_duration_since(now) / 2;
        let (first, other) = match tokio::time::timeout_at(fallback, &mut preferred).await {
            Ok(Ok(None)) => return request(!candidate.prefer_algo).await,
            Ok(Err(e)) => (Err(e), Box::pin(request(!candidate.prefer_algo))),
            Ok(result) => return result,
            Err(_) => {
                let mut alternate = Box::pin(request(!candidate.prefer_algo));
                tokio::select! {
                    result = &mut preferred => (result, alternate),
                    result = &mut alternate => (result, preferred),
                }
            }
        };

        // An unacknowledged parent can rule out a child only after an explicit regular miss
        let unbound_parent = |report: &OrderStatusReport, algo: &BinanceFuturesAlgoOrder| {
            venue_id.is_none()
                && report.venue_order_id == VenueOrderId::new(algo.algo_id.to_string())
        };

        match first {
            Ok(Some((report, Some(algo)))) if unbound_parent(&report, &algo) => {
                Ok(other.await?.or(Some((report, Some(algo)))))
            }
            Ok(Some(order)) => Ok(Some(order)),
            Ok(None) => other.await,
            Err(e)
                if e.downcast_ref::<BinanceFuturesHttpError>()
                    .is_some_and(|http_error| {
                        http_error.is_retryable()
                            || matches!(http_error, BinanceFuturesHttpError::RetryBudgetExceeded(_))
                    }) =>
            {
                match other.await? {
                    Some((report, Some(algo))) if unbound_parent(&report, &algo) => Err(e),
                    result => Ok(result),
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn request_regular_fill_order(
        &self,
        instrument: &InstrumentAny,
        candidate: &FillOrderCandidate,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<BinanceFuturesAlgoOrder>)>> {
        let id = candidate.client_order_id;

        let (client_id, child) = match candidate.lookup {
            BinanceFuturesAlgoLookup::ChildId(child)
            | BinanceFuturesAlgoLookup::RegularId(child) => (None, Some(child)),
            _ => (Some(id), None),
        };

        let params = order_query_params(instrument.id(), client_id, child)?;

        let Some((mut report, _)) = self
            .request_order_status(
                instrument,
                params,
                client_id,
                child,
                BinanceFuturesAlgoLookup::Skip,
                None,
            )
            .await?
        else {
            return Ok(None);
        };

        match candidate.lookup {
            BinanceFuturesAlgoLookup::RegularId(expected) if report.venue_order_id != expected => {
                return Ok(None);
            }
            // A proven child can have a different client ID from its parent
            BinanceFuturesAlgoLookup::ChildId(child) if report.venue_order_id == child => {
                report.client_order_id = Some(id);
            }
            BinanceFuturesAlgoLookup::ChildId(_) => return Ok(None),
            // Only Algo Service can link a cached parent to a different matching-engine ID
            BinanceFuturesAlgoLookup::ClientAlgoId(Some(parent))
                if report.venue_order_id != parent =>
            {
                return Ok(None);
            }
            _ => {}
        }

        Ok(Some((report, None)))
    }

    async fn request_algo_fill_order(
        &self,
        instrument: &InstrumentAny,
        candidate: &FillOrderCandidate,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<BinanceFuturesAlgoOrder>)>> {
        let instrument_id = instrument.id();

        let algo = match self
            .http_client
            .query_algo_order(candidate.client_order_id)
            .await
        {
            Ok(algo) => algo,
            Err(BinanceFuturesHttpError::BinanceError {
                code: BINANCE_NO_SUCH_ORDER_CODE,
                ..
            }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let mut result = BinanceFuturesAlgoOrderQueryResult { algo, actual: None };
        let ts_init = self.clock.get_time_ns();
        let child = result
            .algo
            .actual_order_id
            .as_deref()
            .filter(|id| !id.is_empty());

        let id = match child {
            // Only the child may carry the position side needed to validate a hedge-mode fill
            Some(id) if result.algo.position_side.is_none() => id,
            _ => {
                let (report, _) = self.algo_order_report(&result, instrument, ts_init, None)?;

                // A parent-only response cannot supply the quantity of a known child
                if report.venue_order_id == VenueOrderId::new(result.algo.algo_id.to_string())
                    && let BinanceFuturesAlgoLookup::ClientAlgoId(Some(id)) = candidate.lookup
                    && id != report.venue_order_id
                {
                    return Ok(None);
                }

                // A FINISHED parent can omit or underreport the child's executed quantity
                let incomplete =
                    report.order_status.is_closed() && report.filled_qty < report.quantity;

                let Some(id) = child.filter(|_| {
                    report.quantity.is_zero() || candidate.requires_quantity || incomplete
                }) else {
                    return Ok(Some((report, Some(result.algo))));
                };

                id
            }
        };

        result.actual = self
            .http_client
            .query_algo_order_actual(instrument_id, id.parse()?)
            .await?;

        if result.actual.is_none() {
            return Ok(None);
        }

        let (enriched, complete) = self.algo_order_report(&result, instrument, ts_init, None)?;
        Ok(complete.then_some((enriched, Some(result.algo))))
    }

    async fn resolve_fill_order_ids(
        &self,
        instrument: &InstrumentAny,
        candidates: FillOrderCandidates,
        collected: &mut CollectedFillReports,
    ) -> anyhow::Result<()> {
        // A position check can see a trade before the private stream binds the venue order ID
        let mut sides = AHashSet::new();
        let mut unbound = AHashSet::new();

        for fill in &collected.reports {
            if !candidates.bound.contains(&fill.venue_order_id) {
                sides.insert(fill.order_side);
                unbound.insert(fill.venue_order_id);
            }
        }

        // The live node collects instruments sequentially under one reconciliation deadline
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);

        // Look up bound orders only for their own trades
        let pending = candidates
            .pending
            .into_iter()
            .filter(|candidate| match candidate.lookup {
                BinanceFuturesAlgoLookup::RegularId(id) | BinanceFuturesAlgoLookup::ChildId(id) => {
                    unbound.contains(&id)
                }
                _ => sides.contains(&candidate.side),
            });

        let mut lookups = stream::iter(pending)
            .map(|candidate| async move {
                let request = self.request_fill_order(instrument, &candidate, deadline);
                let result = tokio::time::timeout_at(deadline, request).await;
                (candidate, result)
            })
            .buffer_unordered(MAX_CONCURRENT_FILL_ORDER_LOOKUPS);

        while let Some((candidate, result)) = lookups.next().await {
            let client_order_id = candidate.client_order_id;
            let side = candidate.side;
            collected.checked.insert(client_order_id);

            let (order, algo) = match result {
                Ok(Ok(Some(identity))) => identity,
                Ok(Ok(None)) | Err(_) => {
                    collected.unresolved.insert(side);
                    continue;
                }
                Ok(Err(e)) => {
                    log::warn!("Failed to resolve Binance Futures order {client_order_id}: {e}");
                    collected.unresolved.insert(side);
                    continue;
                }
            };

            anyhow::ensure!(
                order.client_order_id == Some(client_order_id) && order.order_side == Some(side),
                "Binance Futures order identity mismatch for {client_order_id}"
            );

            // Only the matching-engine ID can identify a trade, even when executedQty lags
            let parent = algo
                .as_ref()
                .map(|order| VenueOrderId::new(order.algo_id.to_string()));

            if let Some(algo) = algo
                && parent == Some(order.venue_order_id)
            {
                if !matches!(
                    algo.algo_status,
                    Some(
                        BinanceAlgoStatus::New
                            | BinanceAlgoStatus::Canceled
                            | BinanceAlgoStatus::Expired
                            | BinanceAlgoStatus::Rejected
                    )
                ) || algo.trigger_time.is_some_and(|ts| ts > 0)
                    || !order.filled_qty.is_zero()
                {
                    collected.unresolved.insert(side);
                }

                continue;
            }

            let venue_order_id = order.venue_order_id;
            anyhow::ensure!(
                collected
                    .identities
                    .insert(venue_order_id, (order, parent))
                    .is_none(),
                "Ambiguous Binance Futures venue order ID {venue_order_id}"
            );
        }

        Ok(())
    }

    fn excludes_unresolved_fill_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<bool> {
        let Ok(raw) = self.http_client.instrument_metadata(instrument_id) else {
            let raw_symbol = format_binance_symbol(&instrument_id);

            if filter_values(&self.config.instrument_provider, "symbols")?
                .is_some_and(|symbols| !symbols.contains(&raw_symbol.to_ascii_uppercase()))
            {
                return Ok(true);
            }

            let symbol = instrument_id.symbol.inner();

            let excluded = match self.product_type {
                BinanceProductType::UsdM => {
                    format_instrument_id(&Ustr::from(raw_symbol.as_str()), self.product_type)
                        != instrument_id
                }
                BinanceProductType::CoinM => {
                    // Both Futures products preserve the dated delivery symbol.
                    !symbol.as_str().ends_with("_PERP")
                        && format_instrument_id(&symbol, BinanceProductType::UsdM) != instrument_id
                }
                _ => false,
            };

            return Ok(excluded);
        };

        let (base, quote, contract_type) = match &raw {
            BinanceFuturesInstrument::UsdM(raw) => {
                (raw.base_asset, raw.quote_asset, raw.contract_type.as_str())
            }
            BinanceFuturesInstrument::CoinM(raw) => {
                (raw.base_asset, raw.quote_asset, raw.contract_type.as_str())
            }
        };

        let selector =
            BinanceInstrumentSelector::new(&self.config.instrument_provider, self.product_type)?;
        Ok(!selector.includes(
            instrument_id,
            raw.symbol().as_str(),
            base.as_str(),
            quote.as_str(),
            Some(contract_type),
        ))
    }

    async fn collect_fill_history(
        &self,
        cmd: &GenerateFillReports,
        instrument: &InstrumentAny,
        snapshot: Option<(UnixNanos, UnixNanos)>,
    ) -> anyhow::Result<(Vec<FillReport>, bool)> {
        let instrument_id = instrument.id();
        let (mut trades, mut complete) = self
            .query_fill_history(cmd, instrument_id, snapshot)
            .await?;
        trades.sort_unstable_by_key(|trade| (trade.time, trade.id));

        let ts_init = self.clock.get_time_ns();
        let mut reports = Vec::with_capacity(trades.len());

        for trade in trades {
            let result = self.generate_fill_report(cmd, &trade, instrument, ts_init);
            match result {
                Ok(report) => reports.push(report),
                Err(e) if snapshot.is_some() && !e.is::<BinanceFuturesFillCommissionError>() => {
                    log::warn!(
                        "Failed to report Binance Futures fill {} for {instrument_id}: {e}",
                        trade.id,
                    );
                    complete = false;
                }
                Err(e) => return Err(e),
            }
        }

        crate::common::execution::log_report_receipt(
            reports.len(),
            "FillReport",
            cmd.log_receipt_level,
        );
        Ok((reports, complete))
    }

    async fn query_fill_history(
        &self,
        cmd: &GenerateFillReports,
        instrument_id: InstrumentId,
        snapshot: Option<(UnixNanos, UnixNanos)>,
    ) -> anyhow::Result<(Vec<BinanceUserTrade>, bool)> {
        let order_id = cmd
            .venue_order_id
            .map(|id| {
                id.inner()
                    .parse::<i64>()
                    .context("invalid fill report venue order ID")
            })
            .transpose()?;

        let now = self.clock.get_time_ns();
        let start = cmd.start.map(|start| start.as_millis() as i64);
        let end = cmd
            .end
            .or_else(|| snapshot.map(|(_, cutoff)| cutoff))
            .or_else(|| start.map(|_| now))
            .map_or(i64::MAX, |end| end.as_millis() as i64);
        let mut complete = true;

        if let Some(requested_start) = cmd.start {
            anyhow::ensure!(
                requested_start.as_millis() as i64 <= end,
                "fill report start time must not exceed end time"
            );
            let complete_start = user_trades_complete_start(cmd.ts_init, now);
            if requested_start < complete_start {
                anyhow::ensure!(
                    snapshot.is_some(),
                    "Binance Futures fill report range is incomplete: start {requested_start} precedes complete-history boundary {complete_start}"
                );
                log::warn!(
                    "Binance Futures fill history for {instrument_id} starts before the complete-history boundary {complete_start}"
                );
                complete = false;
            }
        } else {
            anyhow::ensure!(
                cmd.end.is_none(),
                "Binance Futures fill report end time requires start time for a complete range"
            );
        }

        let report_start = snapshot.map_or(i64::MIN, |(start, _)| {
            start.as_u64().div_ceil(NANOSECONDS_IN_MILLISECOND) as i64
        });

        let mut params = BinanceUserTradesParams {
            symbol: format_binance_symbol(&instrument_id),
            order_id,
            start_time: start,
            end_time: None,
            from_id: start.is_none().then_some(0),
            limit: Some(USER_TRADES_PAGE_LIMIT),
            recv_window: None,
        };

        let mut trades = Vec::new();
        let mut seen_trade_ids = AHashSet::new();

        loop {
            let window_end = params.start_time.map_or(end, |start| {
                start.saturating_add(USER_TRADES_MAX_INTERVAL_MS).min(end)
            });

            params.end_time = params.start_time.map(|_| window_end);
            let window_start = params.start_time.unwrap_or(i64::MIN).max(report_start);
            let result = self
                .query_fill_history_window(
                    params.clone(),
                    window_start..=window_end,
                    snapshot.is_some(),
                    &mut trades,
                    &mut seen_trade_ids,
                )
                .await;

            match result {
                Ok(window_complete) => complete &= window_complete,
                Err(e) if snapshot.is_some() && !e.is::<BinanceFuturesFillCommissionError>() => {
                    log::warn!(
                        "Failed to recover Binance Futures fill history for {instrument_id}: {e}"
                    );
                    complete = false;
                }
                Err(e) => return Err(e),
            }

            if window_end >= end {
                break;
            }

            params.start_time = Some(window_end + 1);
        }

        Ok((trades, complete))
    }

    async fn query_fill_history_window(
        &self,
        mut params: BinanceUserTradesParams,
        window: RangeInclusive<i64>,
        allow_partial: bool,
        trades: &mut Vec<BinanceUserTrade>,
        seen_trade_ids: &mut AHashSet<i64>,
    ) -> anyhow::Result<bool> {
        let mut complete = true;

        loop {
            let page = if allow_partial {
                let rows = self.http_client.query_user_trade_history(&params).await?;
                FuturesTradePage::parse(rows, &params.symbol, &window, self.config.bnfcr_currency)?
            } else {
                let trades = self.http_client.query_user_trades(&params).await?;
                anyhow::ensure!(
                    trades
                        .iter()
                        .all(|trade| trade.symbol.as_str() == params.symbol),
                    "Binance Futures fill history returned an unexpected symbol for {}",
                    params.symbol
                );
                FuturesTradePage::from_trades(trades, *window.end())
            };

            complete &= page.complete;
            trades.extend(page.trades.into_iter().filter(|trade| {
                window.contains(&trade.time)
                    && params.order_id.is_none_or(|id| trade.order_id == id)
                    && seen_trade_ids.insert(trade.id)
            }));

            if !page.has_more {
                return Ok(complete);
            }

            let next_id = page
                .last_id
                .and_then(|id| id.checked_add(1))
                .context("Binance Futures user trade page has no usable cursor")?;
            anyhow::ensure!(
                params.from_id.is_none_or(|cursor| next_id > cursor),
                "Binance user-trades pagination made no progress"
            );

            params.from_id = Some(next_id);
            params.start_time = None;
            params.end_time = None;
        }
    }

    fn generate_fill_report(
        &self,
        cmd: &GenerateFillReports,
        trade: &BinanceUserTrade,
        instrument: &InstrumentAny,
        ts_init: UnixNanos,
    ) -> anyhow::Result<FillReport> {
        let mut report = trade.to_fill_report(
            self.account_id,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            self.config.bnfcr_currency,
            ts_init,
        )?;
        let hedge_leg = cmd.venue_order_id.is_some()
            && matches!(
                trade.position_side,
                Some(BinancePositionSide::Long | BinancePositionSide::Short)
            );
        report.venue_position_id = make_venue_position_id(
            self.config.use_position_ids || hedge_leg,
            instrument.id(),
            trade.position_side,
        )?;
        Ok(report)
    }

    async fn collect_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<CollectedPositionReports> {
        if let Some(instrument_id) = cmd.instrument_id
            && self
                .http_client
                .instrument_reconciliation(&instrument_id)
                .is_none()
        {
            if self.config.instrument_provider.excludes(instrument_id) {
                log::debug!(
                    "Dropping out-of-scope Binance Futures position request for instrument {instrument_id}"
                );
                return Ok(CollectedPositionReports::default());
            }

            anyhow::bail!(
                "Binance Futures position request has unresolved instrument {instrument_id}"
            );
        }

        let symbol = cmd.instrument_id.map(|id| format_binance_symbol(&id));

        let mut builder = BinancePositionRiskParamsBuilder::default();
        if let Some(s) = symbol {
            builder.symbol(s);
        }

        let params = builder.build().map_err(|e| anyhow::anyhow!("{e}"))?;

        let positions = self.http_client.query_positions(&params).await?;

        let mut instruments = AHashMap::new();

        let mut collected = CollectedPositionReports {
            log_receipt_level: Some(cmd.log_receipt_level),
            ..Default::default()
        };

        for position in positions {
            let instrument_id = format_instrument_id(&position.symbol, self.product_type);
            if self.config.instrument_provider.excludes(instrument_id) {
                log::debug!(
                    "Dropping out-of-scope Binance Futures position for instrument {instrument_id}"
                );
                continue;
            }

            let position_amt = match position.position_amt.parse::<Decimal>() {
                Ok(value) => value,
                Err(e) => {
                    log::warn!(
                        "Failed to parse Futures position_amt for symbol={}: {e}",
                        position.symbol
                    );
                    collected.failed += 1;
                    continue;
                }
            };

            if position_amt.is_zero() {
                if self.config.use_position_ids {
                    let position_side = match position.position_side {
                        Some(BinancePositionSide::Long) => PositionSide::Long,
                        Some(BinancePositionSide::Short) => PositionSide::Short,
                        _ => continue,
                    };

                    let venue_position_id =
                        make_venue_position_id(true, instrument_id, position.position_side)?
                            .expect("hedge position sides always produce an ID");

                    let report = CollectedPositionReport {
                        instrument_id,
                        position_side,
                        venue_position_id: Some(venue_position_id),
                        report: Ok(None),
                    };

                    collected.rows.push((position.symbol, report));
                }

                continue;
            }

            let Some(instrument) = self.report_instrument(&mut instruments, instrument_id) else {
                log::warn!(
                    "Failed to create Futures position report for symbol={}: instrument {instrument_id} is unresolved",
                    position.symbol
                );
                collected.failed += 1;
                continue;
            };

            match self.create_position_report(
                &position,
                instrument.id(),
                position_amt,
                instrument.size_precision(),
            ) {
                Ok(report) => collected.rows.push((position.symbol, report)),
                Err(e) => {
                    log::warn!(
                        "Failed to create Futures position report for symbol={}: {e}",
                        position.symbol
                    );
                    collected.failed += 1;
                }
            }
        }

        Ok(collected)
    }

    fn report_instrument<'a>(
        &self,
        instruments: &'a mut AHashMap<InstrumentId, Option<InstrumentAny>>,
        instrument_id: InstrumentId,
    ) -> Option<&'a InstrumentAny> {
        instruments
            .entry(instrument_id)
            .or_insert_with(|| self.http_client.instrument_reconciliation(&instrument_id))
            .as_ref()
    }

    fn create_position_report(
        &self,
        position: &BinancePositionRisk,
        instrument_id: InstrumentId,
        position_amount: Decimal,
        size_precision: u8,
    ) -> anyhow::Result<CollectedPositionReport> {
        let entry_price: Decimal = position
            .entry_price
            .parse()
            .context("invalid entry_price")?;

        let position_side = if position_amount > Decimal::ZERO {
            PositionSide::Long
        } else {
            PositionSide::Short
        };

        if self.config.use_position_ids {
            match position.position_side {
                Some(BinancePositionSide::Long) => anyhow::ensure!(
                    position_side == PositionSide::Long,
                    "position_side LONG conflicts with negative position_amt"
                ),
                Some(BinancePositionSide::Short) => anyhow::ensure!(
                    position_side == PositionSide::Short,
                    "position_side SHORT conflicts with positive position_amt"
                ),
                _ => {}
            }
        }

        let venue_position_id = make_venue_position_id(
            self.config.use_position_ids,
            instrument_id,
            position.position_side,
        )?;

        let ts_now = self.clock.get_time_ns();

        let report = Quantity::from_decimal_dp(position_amount.abs(), size_precision)
            .map(|quantity| {
                PositionStatusReport::new(
                    self.account_id,
                    instrument_id,
                    position_side,
                    quantity,
                    ts_now,
                    ts_now,
                    Some(UUID4::new()),
                    venue_position_id,
                    Some(entry_price),
                )
            })
            .map(Some)
            .map_err(Into::into);

        Ok(CollectedPositionReport {
            instrument_id,
            position_side,
            venue_position_id,
            report,
        })
    }
}

struct CollectedOpenOrderReports {
    orders: Vec<OpenOrderStatusReport>,
    positions: Option<CollectedPositionReports>,
}

impl CollectedOpenOrderReports {
    fn finish(
        mut self,
        core: &ExecutionClientCore,
        log_receipt_level: LogLevel,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        if let Some(positions) = self.positions {
            let position_reports = positions.finish(core)?;
            restore_close_position_quantities(&mut self.orders, &position_reports);
        }

        crate::common::execution::log_report_receipt(
            self.orders.len(),
            "OrderStatusReport",
            log_receipt_level,
        );
        Ok(self
            .orders
            .into_iter()
            .map(|report| report.report)
            .collect())
    }
}

pub(super) fn clear_fill_position_ids(fills: &mut [FillReport]) {
    for fill in fills {
        fill.venue_position_id = None;
    }
}

fn recovered_fill_quantity<'a>(
    cached: Option<&OrderAny>,
    fills: impl Iterator<Item = &'a FillReport>,
) -> Decimal {
    let known: AHashSet<_> = cached
        .iter()
        .flat_map(|order| order.trade_ids().into_iter().copied())
        .collect();
    cached.map_or(Decimal::ZERO, |order| order.filled_qty().as_decimal())
        + fills
            .filter(|fill| !known.contains(&fill.trade_id))
            .map(|fill| fill.last_qty.as_decimal())
            .sum::<Decimal>()
}

fn fill_matches_order(fill: &FillReport, order: &OrderStatusReport) -> bool {
    Some(fill.order_side) == order.order_side && fill.venue_position_id == order.venue_position_id
}

fn unconfirmed_algo_order(order: &OrderAny, state: &WsDispatchState) -> bool {
    is_algo_order_type(order.order_type())
        && order.filled_qty().is_zero()
        && matches!(
            BinanceFuturesAlgoLookup::for_fill(order, state),
            BinanceFuturesAlgoLookup::ClientAlgoId(_)
        )
}

fn requires_fill_order_check(order: &OrderAny, state: &WsDispatchState) -> bool {
    order.status() == OrderStatus::Submitted || requires_fill_quantity(order, state)
}

fn requires_bound_fill_check(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    state: &WsDispatchState,
) -> anyhow::Result<bool> {
    anyhow::ensure!(
        order.venue_order_id() != Some(venue_order_id) || !state.has_pending_limit_update(order),
        "Binance Futures order {} awaits a cached amendment",
        order.client_order_id()
    );
    Ok(is_algo_order_type(order.order_type()) || requires_fill_order_check(order, state))
}

fn requires_fill_quantity(order: &OrderAny, state: &WsDispatchState) -> bool {
    (order.is_open() || order.is_inflight()) && order.is_reduce_only()
        || is_algo_order_type(order.order_type())
            && state.has_terminal_qty_pending(&order.client_order_id())
}

fn order_report_position_id(
    report: &OrderStatusReport,
    position_side: Option<BinancePositionSide>,
    use_position_ids: bool,
    unkeyed_filled_qty: Option<Quantity>,
) -> anyhow::Result<Option<PositionId>> {
    let required =
        use_position_ids && unkeyed_filled_qty.is_none_or(|local| report.filled_qty > local);
    make_venue_position_id(required, report.instrument_id, position_side)
}

pub(super) fn awaiting_algo_child(algo: &BinanceFuturesAlgoOrder) -> bool {
    algo.algo_status == Some(BinanceAlgoStatus::Triggering)
        && algo.actual_order_id.as_deref().is_none_or(str::is_empty)
}

pub(super) fn validate_algo_execution(
    algo: &BinanceFuturesAlgoOrder,
    report: &OrderStatusReport,
    actual: Option<&BinanceFuturesOrder>,
    complete: bool,
) -> anyhow::Result<()> {
    if actual.is_some()
        && let Some(qty) = algo.executed_qty.as_deref()
    {
        anyhow::ensure!(
            qty.parse::<Decimal>()? <= report.filled_qty.as_decimal(),
            "Binance Futures child {} execution lags its conditional order",
            report.venue_order_id
        );
    }

    if report.filled_qty.is_zero() {
        return Ok(());
    }

    anyhow::ensure!(
        algo.actual_order_id.as_deref() == Some(report.venue_order_id.as_str())
            && report.venue_order_id != VenueOrderId::new(algo.algo_id.to_string()),
        "Binance Futures conditional fill has no matching-engine order ID"
    );
    // Hedge-mode closes omit reduceOnly on the wire
    let position_side = actual
        .and_then(|order| order.position_side)
        .or(algo.position_side);
    let may_close_leg = position_side.is_none()
        || position_side == determine_position_side(true, algo.side.into(), true);
    let reduce_only =
        report.reduce_only || actual.is_some_and(|order| order.reduce_only == Some(true));
    anyhow::ensure!(
        actual.is_some() && complete || !(reduce_only || may_close_leg),
        "Binance Futures reduce-only fill has no matching-engine quantity"
    );
    Ok(())
}

pub(super) fn validate_report_quantity(report: &OrderStatusReport) -> anyhow::Result<()> {
    anyhow::ensure!(
        report.filled_qty <= report.quantity,
        "Binance Futures filled quantity exceeds order quantity for {}",
        report.venue_order_id
    );
    Ok(())
}

fn has_current_amendment(order: &OrderAny, report: &OrderStatusReport) -> bool {
    (order.price() != report.price || order.quantity() != report.quantity)
        && order.events_ref().iter().any(|event| {
            matches!(event, OrderEventAny::Updated(update) if update.ts_event >= report.ts_last)
        })
}

fn validate_recovery_quantity(order: &OrderAny, report: &OrderStatusReport) -> anyhow::Result<()> {
    anyhow::ensure!(
        !report.quantity.is_zero() && report.quantity >= order.filled_qty(),
        "Invalid Binance Futures quantity for {}",
        order.client_order_id()
    );

    // Conditional updates can identify the child without carrying its matching-engine size
    if order.order_type() == OrderType::Limit && order.quantity() != report.quantity {
        let mut latest = None;
        let mut seen = order.init_event().quantity == report.quantity;

        for event in order.events_ref() {
            if let OrderEventAny::Updated(update) = event {
                latest = latest.max(Some(update.ts_event));
                seen |= update.quantity == report.quantity;
            }
        }

        let requires_upsize = (order.quantity()..=report.quantity).contains(&report.filled_qty);
        let terminal_downsize = report.quantity < order.quantity()
            && report.order_status == OrderStatus::Filled
            && report.filled_qty == report.quantity;

        let stale = latest.is_some_and(|ts| {
            ts > report.ts_last
                || ts == report.ts_last
                    && !requires_upsize
                    && !terminal_downsize
                    && (seen || report.quantity > order.quantity())
        });

        anyhow::ensure!(
            !stale,
            "Binance Futures quantity is stale for {}",
            order.client_order_id()
        );
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum FillRecovery<'a> {
    Query(Option<VenueOrderId>),
    Position(&'a FillReport),
}

fn prepare_recovered_order(
    dispatch_state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    order: &OrderAny,
    report: &OrderStatusReport,
    parent: Option<VenueOrderId>,
    identity: Option<&mut OrderIdentity>,
    recovery: FillRecovery<'_>,
) -> anyhow::Result<bool> {
    let id = order.client_order_id();
    let child = report.venue_order_id;

    // Retry a rejected binding, but avoid duplicating a promotion queued during HTTP
    let (position_fill, refresh) = match recovery {
        FillRecovery::Query(initial_child) => (None, initial_child == Some(child)),
        FillRecovery::Position(fill) => (Some(fill), true),
    };

    let tracked = identity.is_some() || dispatch_state.is_terminal(&id);
    let algo = is_algo_order_type(order.order_type());
    let resize = order.quantity() != report.quantity
        && requires_fill_quantity(order, dispatch_state)
        && (position_fill.is_some()
            || order.order_type() != OrderType::Limit
            || order.is_inflight());
    let bind = order.venue_order_id() != Some(child)
        && (tracked || order.venue_order_id().is_some() || algo && position_fill.is_none());
    let update = bind || resize;

    anyhow::ensure!(
        !dispatch_state.has_pending_limit_update(order),
        "Binance Futures order {id} awaits a cached amendment"
    );
    let changed = !algo
        || dispatch_state.recover_algo_order_id(
            order,
            parent,
            child,
            report.quantity,
            position_fill.is_some() || report.filled_qty.is_positive(),
            identity.as_deref(),
        )?;

    let published = if update && (refresh || changed) {
        Some(publish_recovered_update(
            dispatch_state,
            emitter,
            order,
            report,
            identity.is_some(),
        )?)
    } else {
        None
    };

    if let Some(identity) = identity {
        dispatch_state.record_recovered_order(
            id,
            identity,
            published.as_ref(),
            order.is_reduce_only()
                && (position_fill.is_some() || report.filled_qty > order.filled_qty()),
        );
    }

    if let Some(fill) = position_fill
        && tracked
        && order.status() == OrderStatus::Submitted
    {
        // Project only acceptance. A confirmed trade can precede REST executedQty.
        // Keeping the fill gap lets the engine defer fills and preserve a concurrent cancel
        emitter.send_order_status_report(pre_fill_status(order, report, fill));
        return Ok(false);
    }

    Ok(!update)
}

fn publish_recovered_update(
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    order: &OrderAny,
    report: &OrderStatusReport,
    active: bool,
) -> anyhow::Result<OrderUpdated> {
    let cid = order.client_order_id();

    let price = if order.order_type() == OrderType::Limit && !has_current_amendment(order, report) {
        report.price.or(order.price())
    } else {
        order.price()
    };

    if active
        && order.order_type() == OrderType::Limit
        && let Some(price) = price
    {
        state.record_order_update(cid, report.venue_order_id, report.quantity, price, None);
    }

    let update = OrderUpdated::new(
        emitter.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        cid,
        report.quantity,
        UUID4::new(),
        report.ts_last,
        get_atomic_clock_realtime().get_time_ns(),
        false,
        Some(report.venue_order_id),
        Some(emitter.account_id()),
        price,
        order.trigger_price(),
        None,
        false,
        None,
    );

    state.try_send_order_update(emitter, update, update.ts_event)?;
    Ok(update)
}

fn pre_fill_status(
    order: &OrderAny,
    report: &OrderStatusReport,
    fill: &FillReport,
) -> OrderStatusReport {
    let mut status = report.clone();

    status.order_status =
        if report.ts_triggered.is_some() && TRIGGERABLE_ORDER_TYPES.contains(&order.order_type()) {
            OrderStatus::Triggered
        } else {
            OrderStatus::Accepted
        };

    status.filled_qty = status.filled_qty.max(fill.last_qty);
    status
}

struct FillOrderCandidate {
    client_order_id: ClientOrderId,
    side: OrderSide,
    lookup: BinanceFuturesAlgoLookup,
    prefer_algo: bool,
    requires_quantity: bool,
}

#[derive(Default)]
struct FillOrderCandidates {
    pending: Vec<FillOrderCandidate>,
    bound: AHashSet<VenueOrderId>,
}

#[derive(Default)]
struct CollectedFillReports {
    identities: AHashMap<VenueOrderId, (OrderStatusReport, Option<VenueOrderId>)>,
    reports: Vec<FillReport>,
    checked: AHashSet<ClientOrderId>,
    unresolved: AHashSet<OrderSide>,
}

impl CollectedFillReports {
    fn finish_targeted(
        mut self,
        dispatch: Option<Weak<DispatchCtx>>,
        use_position_ids: bool,
    ) -> anyhow::Result<Vec<FillReport>> {
        if let Some(ctx) = dispatch.and_then(|weak| weak.upgrade())
            && let Some(fill) = self.reports.first()
        {
            anyhow::ensure!(
                !ctx.recovery.lock().fill_blocked(
                    fill.instrument_id,
                    fill.venue_order_id,
                    fill.venue_position_id,
                    true
                ),
                "Binance Futures fill awaits stream recovery"
            );
        }

        if !use_position_ids {
            clear_fill_position_ids(&mut self.reports);
        }

        Ok(self.reports)
    }

    fn validate_fills(&mut self, cache: &Cache, use_position_ids: bool) -> anyhow::Result<()> {
        let mut by_order = AHashMap::new();

        for fill in &self.reports {
            if let Some((status, _)) = self.identities.get(&fill.venue_order_id) {
                let id = status
                    .client_order_id
                    .context("Missing Binance Futures client order ID")?;
                anyhow::ensure!(
                    fill_matches_order(fill, status),
                    "Binance Futures fill conflicts with the side or position of {id}"
                );

                let (_, _, fills) = by_order
                    .entry(fill.venue_order_id)
                    .or_insert_with(|| (id, status, Vec::new()));
                fills.push(fill);
            }
        }

        for (id, status, fills) in by_order.into_values() {
            validate_report_quantity(status)?;
            let cached = cache.order(&id);
            let executed = recovered_fill_quantity(cached.as_deref(), fills.into_iter());
            anyhow::ensure!(
                executed <= status.quantity.as_decimal(),
                "Binance Futures trades exceed order quantity for {id}"
            );
            anyhow::ensure!(
                !status.order_status.is_closed() || executed <= status.filled_qty.as_decimal(),
                "Binance Futures trades exceed terminal executed quantity for {id}"
            );
        }

        if !use_position_ids {
            clear_fill_position_ids(&mut self.reports);

            for (status, _) in self.identities.values_mut() {
                status.venue_position_id = None;
            }
        }

        Ok(())
    }

    fn finish(
        mut self,
        core: &ExecutionClientCore,
        emitter: &ExecutionEventEmitter,
        dispatch_state: &WsDispatchState,
    ) -> anyhow::Result<Vec<FillReport>> {
        let cache = core.cache();
        let mut recovered = AHashMap::new();
        let mut unresolved = false;

        if let Some(fill) = self.reports.first() {
            let inflight = cache.orders_inflight_refs(
                None,
                Some(&fill.instrument_id),
                None,
                Some(&fill.account_id),
                None,
            );

            let unchecked = inflight.into_iter().filter(|order| {
                let id = order.client_order_id();
                order.venue_order_id().is_none()
                    && !self.checked.contains(&id)
                    && cache
                        .client_id(&id)
                        .is_none_or(|client| *client == core.client_id)
            });

            self.unresolved
                .extend(unchecked.map(|order| order.order_side()));
        }

        for report in &mut self.reports {
            if let Some((status, parent)) = self.identities.get(&report.venue_order_id) {
                let id = status
                    .client_order_id
                    .context("Missing Binance Futures client order ID")?;
                report.client_order_id = Some(id);

                anyhow::ensure!(
                    !venue_order_id_conflicts(&cache, id, report.venue_order_id),
                    "Binance Futures fill conflicts with the cached venue order ID for {id}"
                );

                let Some(order) = cache.order(&id) else {
                    continue;
                };

                anyhow::ensure!(
                    order.venue_order_id().is_none()
                        || cached_order_has_venue_id(&order, status.venue_order_id)
                        || order.venue_order_id() == *parent,
                    "Binance Futures fill conflicts with cached order {id}"
                );

                if let std::collections::hash_map::Entry::Vacant(entry) = recovered.entry(id) {
                    validate_recovery_quantity(&order, status)?;
                    entry.insert((order, status, *parent, &*report));
                }

                continue;
            }

            if let Some(id) = cache.client_order_id(&report.venue_order_id)
                && let Some(order) = cache.order(id)
                && order.instrument_id() == report.instrument_id
                && order.account_id() == Some(report.account_id)
                && requires_bound_fill_check(&order, report.venue_order_id, dispatch_state)?
            {
                unresolved |= unconfirmed_algo_order(&order, dispatch_state)
                    || requires_fill_order_check(&order, dispatch_state);
                report.client_order_id = Some(*id);
                continue;
            }

            unresolved |= self.unresolved.contains(&report.order_side)
                && cache
                    .runtime_report_client_order_id(
                        Some(ClientOrderId::new(report.venue_order_id.as_str())),
                        report.venue_order_id,
                        report.account_id,
                        report.instrument_id,
                    )
                    .is_some();
        }

        anyhow::ensure!(
            !unresolved,
            "Binance Futures fill may belong to an unresolved submitted order"
        );

        // Reconcile the whole batch together so offsetting trades remain visible
        let mut ready = true;

        for (order, status, parent, fill) in recovered.into_values() {
            let mut identity = dispatch_state
                .order_identities
                .get_mut(&order.client_order_id());
            ready &= prepare_recovered_order(
                dispatch_state,
                emitter,
                &order,
                status,
                parent,
                identity.as_deref_mut(),
                FillRecovery::Position(fill),
            )?;
        }

        anyhow::ensure!(ready, "Binance Futures fill awaits order reconciliation");
        Ok(self.reports)
    }
}

struct CollectedOrderHistory {
    reports: Vec<OrderStatusReport>,
    algo_order_ids: AHashMap<VenueOrderId, VenueOrderId>,
    complete: bool,
}

struct FuturesTradePage {
    trades: Vec<BinanceUserTrade>,
    last_id: Option<i64>,
    has_more: bool,
    complete: bool,
}

impl FuturesTradePage {
    fn from_trades(trades: Vec<BinanceUserTrade>, end: i64) -> Self {
        Self {
            last_id: trades.iter().map(|trade| trade.id).max(),
            has_more: trades.len() >= USER_TRADES_PAGE_LIMIT as usize
                && trades.iter().all(|trade| trade.time <= end),
            trades,
            complete: true,
        }
    }

    fn parse(
        rows: Vec<Value>,
        symbol: &str,
        window: &RangeInclusive<i64>,
        bnfcr_currency: Currency,
    ) -> anyhow::Result<Self> {
        let mut page = Self {
            trades: Vec::with_capacity(rows.len()),
            last_id: None,
            has_more: rows.len() >= USER_TRADES_PAGE_LIMIT as usize,
            complete: true,
        };

        for row in rows {
            let row_symbol = row["symbol"].as_str();
            if row_symbol.is_some_and(|value| value != symbol) {
                log::warn!(
                    "Binance Futures fill history returned an unexpected symbol for {symbol}"
                );
                page.complete = false;
                continue;
            }

            if let Some(time) = row["time"]
                .as_i64()
                .filter(|time| UnixNanos::from_millis_checked(*time).is_some())
            {
                let id = row_symbol
                    .and_then(|_| row["id"].as_i64())
                    .filter(|id| *id >= 0);
                page.last_id = page.last_id.max(id);
                page.has_more &= id.is_none() || time <= *window.end();

                if !window.contains(&time) {
                    continue;
                }
            }

            if let Some(trade) = Self::decode_trade(&row, symbol, bnfcr_currency)? {
                page.trades.push(trade);
            } else {
                page.complete = false;
            }
        }

        Ok(page)
    }

    fn decode_trade(
        row: &Value,
        symbol: &str,
        bnfcr_currency: Currency,
    ) -> anyhow::Result<Option<BinanceUserTrade>> {
        let result = BinanceUserTrade::deserialize(row)
            .context("invalid user trade record")
            .and_then(|trade| {
                anyhow::ensure!(trade.id >= 0, "invalid user trade ID {}", trade.id);
                UnixNanos::from_millis_checked(trade.time).context("invalid user trade time")?;
                Ok(trade)
            });

        let error = match result {
            Ok(trade) => return Ok(Some(trade)),
            Err(e) => e,
        };

        let commission_field = |field| {
            row.get(field)
                .filter(|value| !value.is_null())
                .map(|value| {
                    value.as_str().ok_or_else(|| {
                        BinanceFuturesFillCommissionError(anyhow::anyhow!(
                            "unexpected {field} value in user trade",
                        ))
                    })
                })
                .transpose()
        };

        parse_futures_fill_commission(
            commission_field("commission")?,
            commission_field("commissionAsset")?,
            bnfcr_currency,
        )?;
        log::warn!("Failed to decode Binance Futures historical fill for {symbol}: {error:#}");
        Ok(None)
    }
}

#[derive(Default)]
struct CollectedPositionReports {
    rows: Vec<(Ustr, CollectedPositionReport)>,
    failed: usize,
    log_receipt_level: Option<LogLevel>,
}

impl CollectedPositionReports {
    fn finish(self, core: &ExecutionClientCore) -> anyhow::Result<Vec<PositionStatusReport>> {
        let mut position_reports_failed = self.failed;
        let mut reports = Vec::with_capacity(self.rows.len());

        for (symbol, row) in self.rows {
            match row.finish(core) {
                Ok(Some(report)) => reports.push(report),
                Ok(None) => {}
                Err(e) => {
                    log::warn!("Failed to create Futures position report for symbol={symbol}: {e}");
                    position_reports_failed += 1;
                }
            }
        }

        anyhow::ensure!(
            position_reports_failed == 0,
            "Failed to process {position_reports_failed} Binance Futures position reports",
        );

        if let Some(level) = self.log_receipt_level {
            crate::common::execution::log_report_receipt(
                reports.len(),
                "PositionStatusReport",
                level,
            );
        }

        Ok(reports)
    }
}

struct CollectedPositionReport {
    instrument_id: InstrumentId,
    position_side: PositionSide,
    venue_position_id: Option<PositionId>,
    report: anyhow::Result<Option<PositionStatusReport>>,
}

impl CollectedPositionReport {
    fn finish(self, core: &ExecutionClientCore) -> anyhow::Result<Option<PositionStatusReport>> {
        if let Some(venue_position_id) = self.venue_position_id {
            ensure_cached_position_id_compatible(
                core,
                self.instrument_id,
                self.position_side,
                venue_position_id,
            )?;
        }

        self.report
    }
}

fn ensure_cached_position_id_compatible(
    core: &ExecutionClientCore,
    instrument_id: InstrumentId,
    position_side: PositionSide,
    venue_position_id: PositionId,
) -> anyhow::Result<()> {
    let cache = core.cache();
    let mut incompatible_ids: Vec<_> = cache
        .positions_open(
            Some(&BINANCE_VENUE),
            Some(&instrument_id),
            None,
            Some(&core.account_id),
            Some(position_side),
        )
        .into_iter()
        .filter(|position| position.id != venue_position_id)
        .map(|position| position.id.to_string())
        .collect();
    incompatible_ids.sort_unstable();

    anyhow::ensure!(
        incompatible_ids.is_empty(),
        "incompatible cached {position_side:?} position IDs for {instrument_id}: {}; expected {venue_position_id}",
        incompatible_ids.join(", "),
    );
    Ok(())
}

fn dispatch_order_list_result(
    emitter: &ExecutionEventEmitter,
    dispatch_state: &WsDispatchState,
    order: &OrderAny,
    result: &BatchOrderResult,
    clock: &'static AtomicTime,
    causation_id: Option<UUID4>,
) {
    match result {
        BatchOrderResult::Success(response) => {
            log::debug!(
                "Order-list leg submit accepted: client_order_id={}, venue_order_id={}",
                order.client_order_id(),
                response.order_id,
            );
        }
        BatchOrderResult::Error(error) => {
            let reason = format!(
                "submit-order-list-error: code={}, msg={}",
                error.code, error.msg
            );

            let reason = match classify_futures_batch_failure(error, reason) {
                CommandFailure::Ambiguous(reason) => {
                    log::warn!(
                        "Ambiguous order-list leg submit for {}, awaiting reconciliation: {reason}",
                        order.client_order_id(),
                    );
                    return;
                }
                CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => reason,
            };

            let ts_now = clock.get_time_ns();
            let client_order_id = order.client_order_id();

            let rejected = OrderRejected::new(
                emitter.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                emitter.account_id(),
                reason.into(),
                UUID4::new(),
                ts_now,
                ts_now,
                false,
                false,
                causation_id,
            );
            dispatch_state.cleanup_terminal(client_order_id);
            emitter.send_order_event(OrderEventAny::Rejected(rejected));
        }
    }
}

fn validate_order(
    client: &BinanceFuturesExecutionClient,
    cmd: &SubmitOrder,
    order: &OrderAny,
) -> Result<ValidatedOrder, OrderDeniedReason> {
    order_type_to_binance_futures(order.order_type())?;
    if let Some(offset_type) = order.trailing_offset_type() {
        if offset_type != TrailingOffsetType::BasisPoints {
            return Err(OrderDeniedReason::UnsupportedTrailingOffsetType { offset_type });
        }

        if let Some(offset) = order.trailing_offset() {
            trailing_offset_to_callback_rate(offset).map_err(|e| {
                OrderDeniedReason::ValidationFailed {
                    detail: format!("invalid trailing offset {offset}: {e}"),
                }
            })?;
        }
    }

    let close_position = cmd
        .params
        .as_ref()
        .and_then(|params| params.get_bool(PARAMS_CLOSE_POSITION))
        .unwrap_or(false);

    let rpi = cmd
        .params
        .as_ref()
        .and_then(|params| params.get_bool("rpi"))
        .unwrap_or(false);

    if rpi {
        if client.product_type != BinanceProductType::UsdM {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: "rpi is only supported for Binance USD-M Futures".to_string(),
            });
        }

        if order.order_type() != OrderType::Limit {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: "rpi is only supported for LIMIT orders".to_string(),
            });
        }

        if !order.is_post_only() {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: "rpi requires post_only=true".to_string(),
            });
        }
    }

    if close_position {
        let order_type = order.order_type();

        if !order.is_reduce_only() {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: "`close_position` requires `reduce_only=true` on the Nautilus order"
                    .to_string(),
            });
        }

        if !matches!(
            order_type,
            OrderType::StopMarket | OrderType::MarketIfTouched
        ) {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: format!(
                    "`close_position` is not supported for order type {order_type:?} on Binance"
                ),
            });
        }
    }

    if let Some(price_match) = cmd
        .params
        .as_ref()
        .and_then(|params| params.get_str("price_match"))
    {
        BinancePriceMatch::from_param(price_match).map_err(|e| {
            OrderDeniedReason::ValidationFailed {
                detail: format!("invalid price_match '{price_match}': {e}"),
            }
        })?;
        let order_type = order.order_type();

        if order.is_post_only() {
            return Err(OrderDeniedReason::unsupported_post_only());
        }

        if order_type != OrderType::Limit {
            return Err(OrderDeniedReason::ValidationFailed {
                detail: format!("price_match is not supported for order type {order_type:?}"),
            });
        }
    }

    let lifetime = determine_futures_order_lifetime(
        client.product_type,
        order.order_type(),
        order.time_in_force(),
        order.expire_time(),
        order.is_post_only(),
        client.config.use_gtd,
        client.clock.get_time_ns(),
    )?;

    if !order.is_post_only() || is_algo_order_type(order.order_type()) {
        BinanceTimeInForce::try_from(lifetime.time_in_force)
            .map_err(|_| OrderDeniedReason::UnsupportedTimeInForce(order.time_in_force()))?;
    }
    let (position_side, venue_position_id) = resolve_order_position_identity(
        client.is_hedge_mode(),
        client.config.use_position_ids,
        order,
    )?;
    validate_submit_position_id(cmd.position_id, venue_position_id)?;

    Ok(ValidatedOrder {
        lifetime,
        position_side,
        venue_position_id,
    })
}

struct ValidatedOrder {
    lifetime: FuturesOrderLifetime,
    position_side: Option<BinancePositionSide>,
    venue_position_id: Option<PositionId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinanceFuturesAlgoLookup {
    Skip,
    AlgoId,
    ClientAlgoId(Option<VenueOrderId>),
    ChildId(VenueOrderId),
    RegularId(VenueOrderId),
}

impl BinanceFuturesAlgoLookup {
    fn for_fill(order: &OrderAny, state: &WsDispatchState) -> Self {
        let lookup = Self::for_order(order, state);
        if lookup == Self::Skip
            && let Some(id) = order.venue_order_id()
        {
            return Self::RegularId(id);
        }

        lookup
    }

    fn for_order(order: &OrderAny, state: &WsDispatchState) -> Self {
        if !is_algo_order_type(order.order_type()) {
            return Self::Skip;
        }

        if let Some(id) = order.venue_order_id()
            && (order
                .venue_order_ids()
                .iter()
                .any(|previous| **previous != id)
                || state.bound_algo_order_id(CancelTarget::from(order)) == Some(id))
        {
            return Self::ChildId(id);
        }

        Self::ClientAlgoId(order.venue_order_id())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FuturesOrderLifetime {
    time_in_force: TimeInForce,
    good_till_date: Option<i64>,
}

struct OpenOrderStatusReport {
    report: OrderStatusReport,
    quantity_free_close_position_side: Option<PositionSide>,
}

#[allow(
    clippy::too_many_arguments,
    reason = "the converter receives one cohesive set of report conversion inputs"
)]
pub(super) fn create_algo_order_status_report_with_coverage(
    result: &BinanceFuturesAlgoOrderQueryResult,
    account_id: AccountId,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    treat_expired_as_canceled: bool,
    use_position_ids: bool,
    ts_init: UnixNanos,
    unkeyed_filled_qty: Option<Quantity>,
) -> anyhow::Result<(OrderStatusReport, bool)> {
    let actual_side = result
        .actual
        .as_ref()
        .and_then(|actual| actual.position_side);
    let position_side = actual_side.or(result.algo.position_side);

    let with_position = |report: OrderStatusReport, complete| -> anyhow::Result<_> {
        let id =
            order_report_position_id(&report, position_side, use_position_ids, unkeyed_filled_qty)?;
        Ok((with_venue_position_id(report, id), complete))
    };

    if let Some(actual) = result.actual.as_ref() {
        match result.algo.to_order_status_report_with_actual(
            actual,
            account_id,
            instrument_id,
            price_precision,
            size_precision,
            treat_expired_as_canceled,
            ts_init,
        ) {
            Ok(report) => return with_position(report, true),
            Err(e) => {
                result.algo.validate_actual_order(actual)?;
                log::warn!(
                    "Failed to convert matching-engine enrichment for algo order {}: {e}; falling back to Algo Service report",
                    result.algo.algo_id
                );
            }
        }
    }

    let report = result.algo.to_order_status_report(
        account_id,
        instrument_id,
        price_precision,
        size_precision,
        ts_init,
    )?;
    with_position(report, result.actual.is_none())
}

fn merge_futures_order_history(
    cache: &Cache,
    client_id: ClientId,
    orders: &mut IndexMap<VenueOrderId, OrderStatusReport>,
    client_order_ids: &mut AHashMap<ClientOrderId, (InstrumentId, VenueOrderId)>,
    rejected_orders: &mut AHashSet<VenueOrderId>,
    history: CollectedOrderHistory,
    window: &RangeInclusive<UnixNanos>,
) -> bool {
    let mut closed_orders = IndexMap::new();
    crate::common::execution::merge_order_history(
        &mut closed_orders,
        history.reports,
        Some(*window.start()),
        *window.end(),
    );
    let mut complete = true;

    for (id, report) in closed_orders {
        if let Err(e) = validate_report_quantity(&report) {
            log::warn!(
                "Dropping Binance Futures historical order for {}: {e}",
                report.instrument_id,
            );
            complete = false;
            rejected_orders.insert(id);
            continue;
        }

        let cached = cached_report_order(cache, report.client_order_id, id);

        let unrecognized_venue_id = cached.as_ref().is_some_and(|order| {
            order.venue_order_id().is_some()
                && !cached_order_has_venue_id(order, id)
                && history
                    .algo_order_ids
                    .get(&id)
                    .is_none_or(|algo_id| !cached_order_has_venue_id(order, *algo_id))
        });

        if unrecognized_venue_id
            || order_report_conflicts_with_cache(cache, client_id, &report, cached.as_deref())
        {
            log::warn!(
                "Dropping Binance Futures historical order {id} for {} with a conflicting cached order",
                report.instrument_id,
            );
            complete = false;
            rejected_orders.insert(id);
            continue;
        }

        match orders.entry(id) {
            Entry::Occupied(entry) if entry.get().instrument_id != report.instrument_id => {
                log::warn!(
                    "Binance Futures historical order {id} is shared by {} and {}",
                    entry.get().instrument_id,
                    report.instrument_id,
                );
                complete = false;
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(entry) => {
                if retain_client_order_identity(client_order_ids, &report, cached.as_deref()) {
                    entry.insert(report);
                } else {
                    log::warn!(
                        "Dropping Binance Futures historical order {id} for {} with a client order ID shared by another order",
                        report.instrument_id,
                    );
                    complete = false;
                    rejected_orders.insert(id);
                }
            }
        }
    }

    complete
}

fn order_query_params(
    instrument_id: InstrumentId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: Option<VenueOrderId>,
) -> anyhow::Result<BinanceOrderQueryParams> {
    let order_id = venue_order_id
        .map(|id| {
            id.inner()
                .parse::<i64>()
                .context("failed to parse venue_order_id as numeric")
        })
        .transpose()?;

    let orig_client_order_id =
        client_order_id.map(|id| encode_broker_id(&id, BINANCE_NAUTILUS_FUTURES_BROKER_ID));
    Ok(BinanceOrderQueryParams {
        symbol: format_binance_symbol(&instrument_id),
        order_id,
        orig_client_order_id,
        recv_window: None,
    })
}

fn order_report_conflicts_with_cache(
    cache: &Cache,
    client_id: ClientId,
    report: &OrderStatusReport,
    cached: Option<&OrderAny>,
) -> bool {
    let venue_order_id = report.venue_order_id;
    let client_order_id = report.client_order_id;
    has_conflicting_order_origin(cache, client_id, client_order_id, venue_order_id)
        || cached.is_some_and(|order| {
            order.instrument_id() != report.instrument_id
                || order.account_id().is_some_and(|id| id != report.account_id)
                || report
                    .order_side
                    .is_some_and(|side| side != order.order_side())
        })
}

fn retain_client_order_identity(
    identities: &mut AHashMap<ClientOrderId, (InstrumentId, VenueOrderId)>,
    report: &OrderStatusReport,
    cached: Option<&OrderAny>,
) -> bool {
    report.client_order_id.is_none_or(|id| {
        let identity = (report.instrument_id, report.venue_order_id);
        let existing = *identities.entry(id).or_insert(identity);
        existing == identity
            || (existing.0 == identity.0
                && cached.is_some_and(|order| {
                    cached_order_has_venue_id(order, existing.1)
                        && cached_order_has_venue_id(order, identity.1)
                }))
    })
}

fn retain_mass_status_fills(
    cache: &Cache,
    client_id: ClientId,
    orders: &IndexMap<VenueOrderId, OrderStatusReport>,
    rejected_orders: &AHashSet<VenueOrderId>,
    fills: &mut Vec<FillReport>,
) -> bool {
    let mut complete = true;
    let mut orphaned = AHashMap::new();

    fills.retain(|fill| {
        let id = fill.venue_order_id;
        let identity = (fill.instrument_id, fill.account_id, fill.order_side);

        let linked = orders
            .get(&id)
            .map(|order| {
                order.instrument_id == fill.instrument_id
                    && order.account_id == fill.account_id
                    && order.order_side == Some(fill.order_side)
            })
            .or_else(|| {
                cached_report_order(cache, fill.client_order_id, id).map(|order| {
                    order.instrument_id() == fill.instrument_id
                        && order.account_id() == Some(fill.account_id)
                        && order.order_side() == fill.order_side
                        && cached_order_has_venue_id(&order, id)
                })
            });

        let conflicting_origin = has_conflicting_order_origin(cache, client_id, fill.client_order_id, id);
        if linked == Some(true) && !conflicting_origin {
            return true;
        }

        complete = false;

        if linked.is_some() || conflicting_origin || rejected_orders.contains(&id) {
            log::warn!(
                "Dropping Binance Futures historical fill {} for {} with a conflicting order {id}",
                fill.trade_id,
                fill.instrument_id,
            );
            return false;
        }

        let group = orphaned.entry(id).or_insert_with(|| {
            log::warn!("Binance Futures historical fills for {} have no matching order {id}", fill.instrument_id);
            Some(identity)
        });

        if group.is_some_and(|existing| existing != identity) {
            log::warn!("Dropping Binance Futures historical fills with conflicting identities for order {id}");
            *group = None;
        }

        true
    });

    if !orphaned.is_empty() {
        fills.retain(|fill| {
            orphaned
                .get(&fill.venue_order_id)
                .is_none_or(Option::is_some)
        });
    }

    complete
}

fn cached_report_order(
    cache: &Cache,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
) -> Option<OrderRef<'_>> {
    client_order_id
        .and_then(|id| cache.order_ref(&id))
        .or_else(|| {
            cache
                .client_order_id(&venue_order_id)
                .and_then(|id| cache.order_ref(id))
        })
}

fn venue_order_id_conflicts(
    cache: &Cache,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> bool {
    cache
        .client_order_id(&venue_order_id)
        .is_some_and(|owner| *owner != client_order_id)
}

fn cached_order_has_venue_id(order: &OrderAny, venue_order_id: VenueOrderId) -> bool {
    order.venue_order_id() == Some(venue_order_id)
        || order.venue_order_ids().contains(&&venue_order_id)
}

fn has_conflicting_order_origin(
    cache: &Cache,
    client_id: ClientId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
) -> bool {
    [
        client_order_id.as_ref(),
        cache.client_order_id(&venue_order_id),
    ]
    .into_iter()
    .flatten()
    .any(|id| {
        cache.order_exists(id)
            && cache
                .client_id(id)
                .is_some_and(|origin| *origin != client_id)
    })
}

fn user_trades_complete_start(ts_init: UnixNanos, ts_now: UnixNanos) -> UnixNanos {
    let oldest_reference = ts_now.saturating_sub(USER_TRADES_MAX_TS_INIT_AGE);
    ts_init
        .max(oldest_reference)
        .saturating_sub(USER_TRADES_COMPLETE_INTERVAL)
}

async fn cancel_order_http(
    http_client: &BinanceFuturesHttpClient,
    instrument_id: InstrumentId,
    venue_order_id: Option<VenueOrderId>,
    client_order_id: ClientOrderId,
    use_algo_cancel: bool,
) -> anyhow::Result<()> {
    if !use_algo_cancel {
        return http_client
            .cancel_order(instrument_id, venue_order_id, Some(client_order_id))
            .await
            .map(|_| ());
    }

    // The algo may have triggered before this session, so a regular cancel can still be needed
    let algo_err = match http_client.cancel_algo_order(client_order_id).await {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };

    if !should_retry_regular_cancel(client_order_id, &algo_err) {
        return Err(algo_err);
    }

    log::debug!("Algo cancel failed, trying regular cancel: {algo_err}");

    match http_client
        .cancel_order(instrument_id, venue_order_id, Some(client_order_id))
        .await
        .map(|_| ())
    {
        Err(e)
            if algo_err
                .downcast_ref::<BinanceFuturesHttpError>()
                .is_none_or(|e| {
                    matches!(
                        classify_futures_http_failure(e),
                        CommandFailure::Ambiguous(_)
                    )
                })
                || e.downcast_ref::<BinanceFuturesHttpError>()
                    .is_some_and(|e| {
                        matches!(classify_futures_http_failure(e), CommandFailure::NotSent(_))
                    }) =>
        {
            Err(algo_err)
        }
        result => result,
    }
}

fn should_retry_regular_cancel(client_order_id: ClientOrderId, error: &anyhow::Error) -> bool {
    let encoded = encode_broker_id(&client_order_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID);

    let error = error
        .downcast_ref::<BinanceFuturesHttpError>()
        .map(|e| match e {
            BinanceFuturesHttpError::IdentityLookup(source) => source.as_ref(),
            e => e,
        });

    legacy_client_order_id(&encoded, BINANCE_NAUTILUS_FUTURES_BROKER_ID).is_none()
        || matches!(
            error,
            Some(BinanceFuturesHttpError::BinanceError {
                code: -2011 | -2013,
                ..
            })
        )
}

fn should_use_algo_cancel(is_algo: bool, is_triggered: bool, has_promoted_id: bool) -> bool {
    is_algo && !is_triggered && !has_promoted_id
}

fn cancel_venue_order_id(
    is_algo: bool,
    venue_order_id: Option<VenueOrderId>,
    promoted_algo_order_id: Option<VenueOrderId>,
) -> Option<VenueOrderId> {
    if is_algo {
        promoted_algo_order_id
    } else {
        venue_order_id
    }
}

fn is_instrument_for_product(instrument: &InstrumentAny, product_type: BinanceProductType) -> bool {
    match product_type {
        BinanceProductType::UsdM => {
            matches!(
                instrument,
                InstrumentAny::CryptoFuture(_)
                    | InstrumentAny::CryptoPerpetual(_)
                    | InstrumentAny::PerpetualContract(_)
            ) && !instrument.is_inverse()
        }
        BinanceProductType::CoinM => {
            matches!(
                instrument,
                InstrumentAny::CryptoFuture(_) | InstrumentAny::CryptoPerpetual(_)
            ) && instrument.is_inverse()
        }
        _ => false,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        cell::RefCell,
        collections::HashMap,
        io::ErrorKind,
        net::TcpListener,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{Json, routing::get};
    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        messages::{ExecutionEvent, ExecutionReport},
    };
    use nautilus_live::ExecutionClientCore;
    use nautilus_model::{
        enums::{AccountType, OmsType, OrderSide, OrderType},
        events::{
            OrderEventAny, OrderExpired,
            order::spec::{OrderPendingCancelSpec, OrderUpdatedSpec},
        },
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, OrderListId, StrategyId, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::stubs::{
            btcusd_bybit, crypto_future_btcusdt, crypto_perpetual_ethusdt, currency_pair_btcusdt,
            perpetual_contract_eurusd,
        },
        orders::{OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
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
            enums::{BinanceOrderStatus, BinanceProductType},
            testing::load_fixture_string,
        },
        config::BinanceExecutionClientConfig,
        futures::{
            http::models::BinanceFuturesUsdExchangeInfo,
            websocket::streams::{
                dispatch::dispatch_order_update, messages::BinanceFuturesOrderUpdateMsg,
            },
        },
    };

    fn http_error(code: i64) -> anyhow::Error {
        anyhow::Error::new(BinanceFuturesHttpError::BinanceError {
            code,
            message: format!("test error {code}"),
            status: 400,
            retry_after: None,
        })
    }

    #[rstest]
    #[case(None, Some("BTCUSDT-PERP.BINANCE-LONG"))]
    #[case(Some("BTCUSDT-PERP.BINANCE-LONG"), Some("BTCUSDT-PERP.BINANCE-LONG"))]
    #[case(Some("P-VIRTUAL-LONG"), None)]
    fn test_validate_submit_position_id_accepts_compatible_identity(
        #[case] submitted_position_id: Option<&str>,
        #[case] venue_position_id: Option<&str>,
    ) {
        validate_submit_position_id(
            submitted_position_id.map(PositionId::from),
            venue_position_id.map(PositionId::from),
        )
        .unwrap();
    }

    #[rstest]
    fn test_validate_submit_position_id_rejects_custom_venue_identity() {
        let error = validate_submit_position_id(
            Some(PositionId::from("P-VIRTUAL-LONG")),
            Some(PositionId::from("BTCUSDT-PERP.BINANCE-LONG")),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "INVALID_POSITION_ID: P-VIRTUAL-LONG; conflicts with canonical Binance Futures venue position ID BTCUSDT-PERP.BINANCE-LONG; omit position_id while use_position_ids=true, or set use_position_ids=false for virtual hedging",
        );
    }

    #[rstest]
    fn test_create_account_state_preserves_info_decimal_values() {
        let json = load_fixture_string("futures/http_json/account_info_v2.json");
        let mut account_info: BinanceFuturesAccountInfo = serde_json::from_str(&json).unwrap();
        account_info.total_wallet_balance = Some("1.0000000000000001".parse().unwrap());
        account_info.total_margin_balance = Some("2.0000000000000002".parse().unwrap());
        account_info.total_initial_margin = Some("3.0000000000000003".parse().unwrap());
        account_info.total_maint_margin = Some("4.0000000000000004".parse().unwrap());
        account_info.total_unrealized_profit = Some("5.0000000000000005".parse().unwrap());
        account_info.total_cross_wallet_balance = Some("6.0000000000000006".parse().unwrap());
        account_info.total_cross_un_pnl = Some("7.0000000000000007".parse().unwrap());
        account_info.available_balance = Some("8.0000000000000008".parse().unwrap());
        account_info.max_withdraw_amount = Some("9.0000000000000009".parse().unwrap());

        let state = BinanceFuturesExecutionClient::create_account_state_from(
            &account_info,
            AccountId::from("BINANCE-001"),
            AccountType::Margin,
            Currency::USDT(),
            get_atomic_clock_realtime(),
        );

        let info = state.info.as_ref().unwrap();
        assert_eq!(info.len(), 9);
        assert_eq!(
            info.get_str("total_wallet_balance"),
            Some("1.0000000000000001")
        );
        assert_eq!(
            info.get_str("total_margin_balance"),
            Some("2.0000000000000002")
        );
        assert_eq!(
            info.get_str("total_initial_margin"),
            Some("3.0000000000000003")
        );
        assert_eq!(
            info.get_str("total_maint_margin"),
            Some("4.0000000000000004")
        );
        assert_eq!(
            info.get_str("total_unrealized_profit"),
            Some("5.0000000000000005")
        );
        assert_eq!(
            info.get_str("total_cross_wallet_balance"),
            Some("6.0000000000000006")
        );
        assert_eq!(
            info.get_str("total_cross_unpnl"),
            Some("7.0000000000000007")
        );
        assert_eq!(
            info.get_str("available_balance"),
            Some("8.0000000000000008")
        );
        assert_eq!(
            info.get_str("max_withdraw_amount"),
            Some("9.0000000000000009")
        );
    }

    #[rstest]
    #[case(-2011, true)]
    #[case(-2013, true)]
    #[case(-2015, false)]
    #[case(-1007, false)]
    fn test_tagged_algo_cancel_fallback_requires_missing_order(
        #[case] code: i64,
        #[case] expected: bool,
        #[values(false, true)] lookup: bool,
    ) {
        let id = ClientOrderId::new("O-20260922-160119-V2-000-8");

        let error = BinanceFuturesHttpError::BinanceError {
            code,
            message: "test".to_string(),
            status: 400,
            retry_after: None,
        };

        let error = if lookup {
            BinanceFuturesHttpError::IdentityLookup(Box::new(error))
        } else {
            error
        };

        let error = anyhow::Error::new(error);

        assert_eq!(should_retry_regular_cancel(id, &error), expected);
        assert!(!should_retry_regular_cancel(
            id,
            &anyhow::anyhow!(BinanceFuturesHttpError::Timeout("lookup".into()))
        ));
        assert!(!should_retry_regular_cancel(
            id,
            &anyhow::anyhow!(BinanceFuturesHttpError::ValidationError(
                "ambiguous identity".into()
            ))
        ));
        assert!(should_retry_regular_cancel(
            ClientOrderId::new("legacy-order"),
            &error
        ));
    }

    #[rstest]
    #[case::regular(false, false, false, false)]
    #[case::untriggered_algo(true, false, false, true)]
    #[case::triggered_algo(true, true, false, false)]
    #[case::promoted_algo(true, false, true, false)]
    fn test_should_use_algo_cancel(
        #[case] is_algo: bool,
        #[case] is_triggered: bool,
        #[case] has_promoted_id: bool,
        #[case] expected: bool,
    ) {
        assert_eq!(
            should_use_algo_cancel(is_algo, is_triggered, has_promoted_id),
            expected
        );
    }

    #[rstest]
    #[case::not_close(BinanceSide::Sell, Some(BinancePositionSide::Long), false, None, None)]
    #[case::positive_quantity(
        BinanceSide::Sell,
        Some(BinancePositionSide::Long),
        true,
        Some("0.001"),
        None
    )]
    #[case::hedge_long(
        BinanceSide::Sell,
        Some(BinancePositionSide::Long),
        true,
        None,
        Some(PositionSide::Long)
    )]
    #[case::hedge_long_zero(
        BinanceSide::Sell,
        Some(BinancePositionSide::Long),
        true,
        Some("0.0000"),
        Some(PositionSide::Long)
    )]
    #[case::hedge_short(
        BinanceSide::Buy,
        Some(BinancePositionSide::Short),
        true,
        None,
        Some(PositionSide::Short)
    )]
    #[case::invalid_hedge_long(BinanceSide::Buy, Some(BinancePositionSide::Long), true, None, None)]
    #[case::invalid_hedge_short(
        BinanceSide::Sell,
        Some(BinancePositionSide::Short),
        true,
        None,
        None
    )]
    #[case::one_way_long(
        BinanceSide::Sell,
        Some(BinancePositionSide::Both),
        true,
        None,
        Some(PositionSide::Long)
    )]
    #[case::one_way_short(
        BinanceSide::Buy,
        Some(BinancePositionSide::Both),
        true,
        None,
        Some(PositionSide::Short)
    )]
    #[case::missing_side(BinanceSide::Buy, None, true, None, Some(PositionSide::Short))]
    #[case::unknown_side(
        BinanceSide::Sell,
        Some(BinancePositionSide::Unknown),
        true,
        None,
        None
    )]
    fn test_quantity_free_close_position_side(
        #[case] side: BinanceSide,
        #[case] position_side: Option<BinancePositionSide>,
        #[case] close_position: bool,
        #[case] quantity: Option<&str>,
        #[case] expected: Option<PositionSide>,
    ) {
        let json = load_fixture_string("futures/http_json/open_algo_orders.json");
        let mut orders: Vec<BinanceFuturesAlgoOrder> = serde_json::from_str(&json).unwrap();
        let mut order = orders.remove(0);
        order.side = side;
        order.position_side = position_side;
        order.close_position = Some(close_position);
        order.quantity = quantity.map(str::to_string);

        assert_eq!(quantity_free_close_position_side(&order), expected);
    }

    #[rstest]
    #[case::regular(
        false,
        Some(VenueOrderId::from("8886774")),
        None,
        Some(VenueOrderId::from("8886774"))
    )]
    #[case::unpromoted_algo(true, Some(VenueOrderId::from("2148719")), None, None)]
    #[case::promoted(
        true,
        Some(VenueOrderId::from("2148719")),
        Some(VenueOrderId::from("22542179")),
        Some(VenueOrderId::from("22542179"))
    )]
    fn test_cancel_venue_order_id(
        #[case] is_algo: bool,
        #[case] venue_order_id: Option<VenueOrderId>,
        #[case] promoted_algo_order_id: Option<VenueOrderId>,
        #[case] expected: Option<VenueOrderId>,
    ) {
        assert_eq!(
            cancel_venue_order_id(is_algo, venue_order_id, promoted_algo_order_id),
            expected
        );
    }

    #[rstest]
    fn test_classify_submit_order_error_gtx_is_post_only() {
        let err = http_error(BINANCE_GTX_ORDER_REJECT_CODE);
        assert!(classify_submit_order_error(&err));
    }

    #[rstest]
    fn test_futures_order_lifetime_encodes_valid_usdm_gtd() {
        let ts_now = UnixNanos::from_seconds(1_700_000_000);
        let expire_time = UnixNanos::from_seconds(1_700_000_601);

        let lifetime = determine_futures_order_lifetime(
            BinanceProductType::UsdM,
            OrderType::Limit,
            TimeInForce::Gtd,
            Some(expire_time),
            false,
            true,
            ts_now,
        )
        .unwrap();

        assert_eq!(lifetime.time_in_force, TimeInForce::Gtd);
        assert_eq!(lifetime.good_till_date, Some(1_700_000_601_000));
    }

    #[rstest]
    #[case::minimum(
        BinanceProductType::UsdM,
        OrderType::Limit,
        UnixNanos::from_seconds(1_700_000_600),
        false,
        "strictly greater"
    )]
    #[case::subsecond(
        BinanceProductType::UsdM,
        OrderType::Limit,
        UnixNanos::from(1_700_000_601_000_000_001),
        false,
        "whole-second precision"
    )]
    #[case::coin_m(
        BinanceProductType::CoinM,
        OrderType::Limit,
        UnixNanos::from_seconds(1_700_000_601),
        false,
        "does not support native GTD"
    )]
    #[case::market(
        BinanceProductType::UsdM,
        OrderType::Market,
        UnixNanos::from_seconds(1_700_000_601),
        false,
        "does not support GTD for order type Market"
    )]
    #[case::post_only(
        BinanceProductType::UsdM,
        OrderType::Limit,
        UnixNanos::from_seconds(1_700_000_601),
        true,
        "UNSUPPORTED_POST_ONLY"
    )]
    fn test_futures_order_lifetime_rejects_invalid_gtd(
        #[case] product_type: BinanceProductType,
        #[case] order_type: OrderType,
        #[case] expire_time: UnixNanos,
        #[case] post_only: bool,
        #[case] expected: &str,
    ) {
        let error = determine_futures_order_lifetime(
            product_type,
            order_type,
            TimeInForce::Gtd,
            Some(expire_time),
            post_only,
            true,
            UnixNanos::from_seconds(1_700_000_000),
        )
        .unwrap_err();

        assert!(error.to_string().contains(expected));
    }

    #[rstest]
    #[case::coin_m_limit(BinanceProductType::CoinM, OrderType::Limit, false)]
    #[case::usd_m_market(BinanceProductType::UsdM, OrderType::Market, false)]
    #[case::usd_m_post_only(BinanceProductType::UsdM, OrderType::Limit, true)]
    fn test_futures_order_lifetime_maps_locally_managed_gtd_to_gtc(
        #[case] product_type: BinanceProductType,
        #[case] order_type: OrderType,
        #[case] post_only: bool,
    ) {
        let lifetime = determine_futures_order_lifetime(
            product_type,
            order_type,
            TimeInForce::Gtd,
            Some(UnixNanos::from_seconds(1_700_000_601)),
            post_only,
            false,
            UnixNanos::from_seconds(1_700_000_000),
        )
        .unwrap();

        assert_eq!(lifetime.time_in_force, TimeInForce::Gtc);
        assert_eq!(lifetime.good_till_date, None);
    }

    #[rstest]
    fn test_futures_order_lifetime_requires_expire_time() {
        let error = determine_futures_order_lifetime(
            BinanceProductType::UsdM,
            OrderType::Limit,
            TimeInForce::Gtd,
            None,
            false,
            true,
            UnixNanos::from_seconds(1_700_000_000),
        )
        .unwrap_err();

        assert_eq!(error, OrderDeniedReason::MissingExpireTime);
    }

    #[rstest]
    fn test_futures_order_lifetime_maximum_exceeds_unix_nanos_range() {
        let maximum_unix_nanos_millis = u64::MAX / NANOSECONDS_IN_MILLISECOND;

        assert!(maximum_unix_nanos_millis < BINANCE_GTD_MAX_MILLIS);
    }

    #[rstest]
    fn test_classify_submit_order_error_dual_side_sync_is_not_post_only() {
        // -4531 is a hedge-mode/account-setup issue, not a post-only rejection.
        // Make sure the new classifier branch does not mark it as post-only.
        let err = http_error(BINANCE_FUTURES_DUAL_SIDE_SYNC_REJECT_CODE);
        assert!(!classify_submit_order_error(&err));
    }

    #[rstest]
    fn test_classify_submit_order_error_other_venue_code_is_not_post_only() {
        let err = http_error(-2010);
        assert!(!classify_submit_order_error(&err));
    }

    #[rstest]
    fn test_classify_submit_order_error_non_binance_error_is_not_post_only() {
        let err = anyhow::anyhow!("network failure");
        assert!(!classify_submit_order_error(&err));
    }

    #[rstest]
    #[case(BINANCE_UNEXPECTED_RESPONSE_CODE)]
    #[case(BINANCE_STATUS_UNKNOWN_CODE)]
    fn test_unknown_status_submit_error_is_ambiguous(#[case] code: i64) {
        let err = http_error(code);
        assert!(matches!(
            classify_futures_http_failure(err.downcast_ref().unwrap()),
            CommandFailure::Ambiguous(_)
        ));
    }

    #[rstest]
    fn test_other_structured_submit_error_is_not_ambiguous() {
        let err = http_error(BINANCE_GTX_ORDER_REJECT_CODE);
        assert!(matches!(
            classify_futures_http_failure(err.downcast_ref().unwrap()),
            CommandFailure::VenueRejected(_)
        ));
    }

    #[rstest]
    fn test_instrument_product_matching_distinguishes_futures_products_from_spot() {
        let usdm = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let generic_perpetual = InstrumentAny::PerpetualContract(perpetual_contract_eurusd());
        let coinm = InstrumentAny::CryptoPerpetual(btcusd_bybit());
        let delivery =
            || crypto_future_btcusdt(2, 6, Price::from("0.01"), Quantity::from("0.000001"));
        let usdm_delivery = InstrumentAny::CryptoFuture(delivery());
        let mut coinm_delivery = delivery();
        coinm_delivery.is_inverse = true;
        let coinm_delivery = InstrumentAny::CryptoFuture(coinm_delivery);
        let spot = InstrumentAny::CurrencyPair(currency_pair_btcusdt());

        assert!(is_instrument_for_product(&usdm, BinanceProductType::UsdM));
        assert!(!is_instrument_for_product(&usdm, BinanceProductType::CoinM));
        assert!(is_instrument_for_product(
            &generic_perpetual,
            BinanceProductType::UsdM
        ));
        assert!(!is_instrument_for_product(
            &generic_perpetual,
            BinanceProductType::CoinM
        ));
        assert!(is_instrument_for_product(&coinm, BinanceProductType::CoinM));
        assert!(!is_instrument_for_product(&coinm, BinanceProductType::UsdM));
        assert!(is_instrument_for_product(
            &usdm_delivery,
            BinanceProductType::UsdM
        ));
        assert!(!is_instrument_for_product(
            &usdm_delivery,
            BinanceProductType::CoinM
        ));
        assert!(is_instrument_for_product(
            &coinm_delivery,
            BinanceProductType::CoinM
        ));
        assert!(!is_instrument_for_product(
            &coinm_delivery,
            BinanceProductType::UsdM
        ));
        assert!(!is_instrument_for_product(&spot, BinanceProductType::UsdM));
        assert!(!is_instrument_for_product(&spot, BinanceProductType::CoinM));
    }

    #[rstest]
    #[case::usdm(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "0.001")]
    #[case::coinm(BinanceProductType::CoinM, "BTCUSD_260925.BINANCE", "1")]
    fn test_submit_conditional_limit_denies_incompatible_post_only(
        #[case] product_type: BinanceProductType,
        #[case] instrument_id: &str,
        #[case] quantity: &str,
        #[values(OrderType::StopLimit, OrderType::LimitIfTouched)] order_type: OrderType,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(TimeInForce::Ioc, TimeInForce::Fok, TimeInForce::Gtd)] time_in_force: TimeInForce,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let (mut client, cache) = test_execution_client_for_product(
            format!("http://{}", listener.local_addr().unwrap()),
            product_type,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(InstrumentId::from(instrument_id))
            .side(side)
            .quantity(Quantity::from(quantity))
            .price(Price::from("50000.0"))
            .trigger_price(Price::from("50000.0"))
            .trigger_type(TriggerType::MarkPrice)
            .time_in_force(time_in_force)
            .post_only(true);

        if time_in_force == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from_seconds(2_000_000_000));
        }

        let order = builder.build();
        let command = SubmitOrder::from_order(
            &order,
            client.core.trader_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        let command_id = command.command_id;
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        client.submit_order(command).unwrap();

        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = rx.try_recv().unwrap() else {
            panic!("Expected OrderDenied");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.causation_id, Some(command_id));
        assert_eq!(denied.reason.as_str(), "UNSUPPORTED_POST_ONLY");
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(client.pending_tasks.is_empty());
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[rstest]
    fn test_unsupported_order_type_denies_the_batch_with_a_list_reason() {
        let (mut client, cache) = test_execution_client("http://127.0.0.1:1".to_string());
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let order_type = OrderType::MarketToLimit;
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-UNSUPPORTED-TYPE"))
            .quantity(Quantity::from("0.01"))
            .build();
        let limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-SUPPORTED-TYPE"))
            .quantity(Quantity::from("0.02"))
            .price(Price::from("50000"))
            .build();
        let command = SubmitOrder::from_order(
            &order,
            client.core.trader_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        let orders = [limit, order];
        for order in &orders {
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        let strategy_id = orders[0].strategy_id();

        let list = OrderList::new(
            OrderListId::from("OL-UNSUPPORTED-TYPE"),
            instrument_id,
            strategy_id,
            orders.iter().map(Order::client_order_id).collect(),
            UnixNanos::default(),
        );

        let list_command = SubmitOrderList::new(
            client.core.trader_id,
            Some(*BINANCE_CLIENT_ID),
            strategy_id,
            list,
            orders
                .iter()
                .map(|order| order.init_event().clone())
                .collect(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let single_result = validate_order(&client, &command, &orders[1]);
        client.submit_order_list(list_command).unwrap();

        assert_eq!(
            single_result.err(),
            Some(OrderDeniedReason::UnsupportedOrderType { order_type })
        );

        for order in &orders {
            let event = rx.try_recv().unwrap();

            let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
                panic!("Expected OrderDenied, was {event:?}");
            };

            assert_eq!(denied.client_order_id, order.client_order_id());
            assert_eq!(
                denied.reason,
                "UNSUPPORTED_ORDER_LIST: UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT"
            );
        }

        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert!(client.pending_tasks.is_empty());
    }

    pub(in crate::futures) fn test_report_client(base_url_http: String) -> FuturesReportClient {
        let (client, _) = test_execution_client(base_url_http);
        client.recovery_report_client()
    }

    pub(in crate::futures) fn test_execution_client(
        base_url_http: String,
    ) -> (BinanceFuturesExecutionClient, Rc<RefCell<Cache>>) {
        test_execution_client_for_product(base_url_http, BinanceProductType::UsdM)
    }

    fn test_execution_client_for_product(
        base_url_http: String,
        product_type: BinanceProductType,
    ) -> (BinanceFuturesExecutionClient, Rc<RefCell<Cache>>) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            *BINANCE_CLIENT_ID,
            *BINANCE_VENUE,
            OmsType::Hedging,
            AccountId::from("BINANCE-001"),
            AccountType::Margin,
            None,
            cache.clone(),
        );
        let config = BinanceExecutionClientConfig {
            product_type,
            base_url_http: Some(base_url_http),
            use_ws_trading: false,
            api_key: Some("test_api_key".into()),
            api_secret: Some("test_api_secret".into()),
            ..Default::default()
        };

        (
            BinanceFuturesExecutionClient::new(core, config).unwrap(),
            cache,
        )
    }

    #[tokio::test]
    async fn test_connect_rejects_blank_credentials_before_startup() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (mut client, _) = test_execution_client(format!("http://{address}"));
        let config = Arc::make_mut(&mut client.config);
        config.base_url_ws = Some(format!("ws://{address}"));
        config.api_secret = Some(" \t".into());

        let error = client.connect().await.unwrap_err();

        assert_eq!(error.to_string(), "`api_secret` must not be blank");
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        assert!(!client.is_connected());
        assert!(client.instrument_subscription.is_none());
    }

    #[tokio::test]
    async fn test_reconnect_closes_previous_listen_key_before_rejecting_blank_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let tx = tx.clone();
            async move {
                tx.send((request.method().clone(), request.uri().path().to_string()))
                    .unwrap();
                axum::Json(serde_json::Value::default())
            }
        });

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut client, _) = test_execution_client(format!("http://{address}"));
        *client.listen_key.write() = Some("previous-key".into());
        client.stop().unwrap();
        let config = Arc::make_mut(&mut client.config);
        config.base_url_ws = Some(format!("ws://{address}"));
        config.api_key = Some("".into());

        let error = client.connect().await.unwrap_err();

        assert_eq!(error.to_string(), "`api_key` must not be blank");
        assert_eq!(
            rx.try_recv().unwrap(),
            (axum::http::Method::DELETE, "/fapi/v1/listenKey".to_string())
        );
        assert!(rx.is_empty());
        assert!(client.listen_key.read().is_none());
        assert!(!client.is_connected());
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_disconnect_clears_pending_modifies() {
        let (mut client, _) = test_execution_client("http://127.0.0.1:9".to_string());
        client.pending_modifies.insert(
            "pending-modify".to_string(),
            PendingModify {
                command_id: UUID4::new(),
                client_order_id: ClientOrderId::from("TEST"),
                venue_order_id: Some(VenueOrderId::from("12345")),
                strategy_id: StrategyId::from("TESTER-001"),
                instrument_id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            },
        );

        client.disconnect().await.unwrap();

        assert!(client.pending_modifies.is_empty());
    }

    async fn wait_for_spawned_tasks(client: &BinanceFuturesExecutionClient) {
        for _ in 0..40 {
            if client.pending_tasks.all_finished() {
                return;
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        panic!("timed out waiting for spawned Binance Futures execution tasks");
    }

    #[rstest]
    #[case::unbound(false, false)]
    #[case::bound(true, false)]
    #[case::other_leg(true, true)]
    #[tokio::test]
    async fn test_query_order_keeps_close_behind_pending_open(
        #[case] bound: bool,
        #[case] other_leg: bool,
    ) {
        use serde_json::json;

        use crate::futures::websocket::streams::messages::BinanceFuturesWsStreamsMessage;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, _) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        client
            .http_client
            .cache_reconciliation_instrument(instrument);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        if other_leg {
            Arc::make_mut(&mut client.config).use_position_ids = false;
        }

        let ctx = client.create_dispatch_context();
        let parent = ClientOrderId::from("stop");
        let strategy = StrategyId::from("TEST-001");
        let close = ClientOrderId::from("testOrder123");

        for (id, order_type, order_side) in [
            (parent, OrderType::StopLimit, OrderSide::Buy),
            (close, OrderType::Limit, OrderSide::Sell),
        ] {
            client.dispatch_state.order_identities.insert(
                id,
                OrderIdentity {
                    instrument_id,
                    strategy_id: strategy,
                    order_side,
                    order_type,
                    price: None,
                    quantity: Quantity::from("0.001"),
                    is_quote_quantity: false,
                    venue_position_id: None,
                },
            );
        }

        let parent_id = VenueOrderId::from("2");

        if bound {
            client
                .dispatch_state
                .insert_algo_order_id(parent, parent_id);
        }

        ctx.capture_recovery_orders();
        let mut buy: BinanceFuturesOrderUpdateMsg = serde_json::from_str(&load_fixture_string(
            "futures/user_data_json/order_update_trade.json",
        ))
        .unwrap();
        buy.order.symbol = Ustr::from("ETHUSDT");
        buy.order.client_order_id = encode_broker_id(
            &ClientOrderId::from("open"),
            BINANCE_NAUTILUS_FUTURES_BROKER_ID,
        );

        if other_leg {
            buy.order.position_side = BinancePositionSide::Short;
        }

        let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(buy)),
            &ctx,
            &recovery_tx,
        );

        let mut sell: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        sell["symbol"] = json!("ETHUSDT");
        sell["side"] = json!("SELL");
        sell["reduceOnly"] = json!(true);

        if other_leg {
            sell["positionSide"] = json!("LONG");
        }

        sell["status"] = json!("FILLED");
        sell["executedQty"] = json!("0.001");
        let mut trade: Value =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        trade["symbol"] = sell["symbol"].clone();
        trade["side"] = sell["side"].clone();
        trade["positionSide"] = sell["positionSide"].clone();
        trade["orderId"] = sell["orderId"].clone();
        trade["buyer"] = json!(false);
        trade["id"] = json!(12_345_679);
        let canceled = json!({
            "algoId": 2, "clientAlgoId": "stop", "algoType": "CONDITIONAL",
            "orderType": "STOP", "symbol": "ETHUSDT", "side": "BUY", "positionSide": "BOTH",
            "quantity": "0.001", "algoStatus": "CANCELED", "actualOrderId": "",
            "actualQty": "0", "triggerPrice": "2000", "price": "2000",
            "createTime": 1000, "updateTime": 2000
        });
        let app = axum::Router::new()
            .route(
                "/fapi/v1/algoOrder",
                get(move || async move { Json(canceled) }),
            )
            .route("/fapi/v1/order", get(move || async move { Json(sell) }))
            .route(
                "/fapi/v1/userTrades",
                get(move || async move { Json([trade]) }),
            );

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        client
            .query_order(QueryOrder::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                strategy,
                instrument_id,
                close,
                None,
                UUID4::new(),
                client.clock.get_time_ns(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        let targeted = GenerateFillReports::new(
            UUID4::new(),
            client.clock.get_time_ns(),
            Some(instrument_id),
            Some(VenueOrderId::from("12345678")),
            None,
            None,
            None,
            Some(UUID4::new()),
            None,
        );

        let task = client.generate_fill_reports_task(&targeted).unwrap();
        task.collection.await;
        let collected = (task.finish)();
        let direct = client.generate_fill_reports(targeted.clone()).await;

        if other_leg {
            server.abort();
            assert!(matches!(rx.try_recv(),
                Ok(ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)))
                if report.client_order_id == Some(close) && report.venue_position_id.is_none()
                    && fills.len() == 1 && fills[0].trade_id == TradeId::from("12345679")
                    && fills[0].venue_position_id.is_none()));

            for result in [collected, direct] {
                let fills = result.unwrap();
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].trade_id, TradeId::from("12345679"));
                assert_eq!(fills[0].venue_position_id, None);
            }

            return;
        }

        assert!(rx.try_recv().is_err());

        let blocked = collected.unwrap_err();
        let direct = direct.unwrap_err();
        assert_eq!(
            blocked.to_string(),
            "Binance Futures fill awaits stream recovery"
        );
        assert_eq!(direct.to_string(), blocked.to_string());

        let report = client
            .generate_order_status_report(&GenerateOrderStatusReport::new(
                UUID4::new(),
                client.clock.get_time_ns(),
                Some(instrument_id),
                Some(parent),
                bound.then_some(parent_id),
                Some(Params::new(
                    [(
                        BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM.to_string(),
                        Value::Bool(true),
                    )]
                    .into(),
                )),
                None,
                None,
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert!(client.dispatch_state.is_terminal(&parent));
        let stream = futures_util::stream::pending();

        let task = tokio::spawn(run_user_stream_dispatch(
            stream,
            ctx,
            recovery_tx,
            dispatch_user_stream_message,
        ));
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            for _ in 0..2 {
                events.push(rx.recv().await.unwrap());
            }
        })
        .await
        .unwrap();

        let ready = client.generate_fill_reports(targeted).await.unwrap();
        server.abort();
        task.abort();

        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].trade_id, TradeId::from("12345679"));

        assert!(matches!(events.as_slice(), [
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(open, buy)),
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(sell, fills)),
        ] if open.client_order_id == Some(ClientOrderId::from("open"))
            && buy.len() == 1 && buy[0].trade_id == TradeId::from("12345678")
            && sell.client_order_id == Some(close)
            && fills.len() == 1 && fills[0].trade_id == TradeId::from("12345679")));
    }

    #[rstest]
    #[case::missing(None, "missing position_side")]
    #[case::unknown(Some("OTHER"), "unknown position_side")]
    #[tokio::test]
    async fn test_targeted_fills_without_position_side(
        #[case] side: Option<&str>,
        #[case] error: &str,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, _) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

        let cmd = GenerateFillReports::new(
            UUID4::new(),
            client.clock.get_time_ns(),
            Some(instrument.id()),
            Some(VenueOrderId::from("12345678")),
            None,
            None,
            None,
            None,
            None,
        );

        client
            .http_client
            .cache_reconciliation_instrument(instrument);
        let mut trade: Value =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        trade["symbol"] = Value::from("ETHUSDT");
        trade["orderId"] = Value::from(12_345_678);
        trade["positionSide"] = Value::from(side);
        let app = axum::Router::new().route(
            "/fapi/v1/userTrades",
            get(move || async move { Json([trade]) }),
        );

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        for enabled in [true, false] {
            Arc::make_mut(&mut client.config).use_position_ids = enabled;
            let task = client.generate_fill_reports_task(&cmd).unwrap();
            task.collection.await;

            for result in [
                (task.finish)(),
                client.generate_fill_reports(cmd.clone()).await,
            ] {
                if enabled {
                    assert_eq!(result.unwrap_err().to_string(), error);
                } else {
                    let reports = result.unwrap();
                    assert_eq!(reports.len(), 1);
                    assert_eq!(reports[0].trade_id, TradeId::from("12345678"));
                    assert_eq!(reports[0].venue_position_id, None);
                }
            }
        }

        server.abort();
    }

    #[rstest]
    #[case::original_size("0.002", "0.001")]
    #[case::missed_upsize("0.004", "0.003")]
    #[tokio::test]
    async fn test_query_order_defers_limit_trades_ahead_of_status(
        #[case] cached_qty: &str,
        #[case] second_qty: &str,
        #[values(false, true)] reduce_only: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, _) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(cached_qty))
            .price(Price::from("50000.00"))
            .reduce_only(reduce_only)
            .build();
        let raw: BinanceFuturesOrder = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        let mut report = raw
            .to_order_status_report(
                client.core.account_id,
                instrument.id(),
                2,
                3,
                false,
                UnixNanos::default(),
            )
            .unwrap();
        report.order_status = OrderStatus::PartiallyFilled;
        report.filled_qty = Quantity::from("0.001");
        report.reduce_only = reduce_only;
        let mut first: Value =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        first["symbol"] = Value::from("ETHUSDT");
        first["orderId"] = Value::from(raw.order_id);
        first["positionSide"] = Value::from("BOTH");
        let mut second = first.clone();
        second["id"] = Value::from(12_345_679);
        second["qty"] = Value::from(second_qty);
        let app = axum::Router::new().route(
            "/fapi/v1/userTrades",
            get(move || async move { Json([first, second]) }),
        );

        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = client.recovery_report_client();

        for qty in [order.quantity(), Quantity::from("0.005")] {
            report.quantity = qty;
            let error = client
                .collect_order_fills(&instrument, &report, Some(&order), UUID4::new())
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Binance Futures trades do not cover the queried order 12345678"
            );
        }

        report.filled_qty = order.quantity();
        let fills = client
            .collect_order_fills(&instrument, &report, Some(&order), UUID4::new())
            .await
            .unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0].trade_id, TradeId::from("12345678"));
        assert_eq!(fills[1].trade_id, TradeId::from("12345679"));
        assert_eq!(fills[0].last_qty, Quantity::from("0.001"));
        assert_eq!(fills[1].last_qty, Quantity::from(second_qty));

        let accepted =
            TestOrderEventStubs::accepted(&order, report.account_id, report.venue_order_id);
        order.apply(accepted).unwrap();
        let pending = OrderPendingCancelSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(report.venue_order_id)
            .account_id(report.account_id)
            .build();
        order.apply(OrderEventAny::PendingCancel(pending)).unwrap();
        let error = client
            .collect_order_fills(&instrument, &report, Some(&order), UUID4::new())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Binance Futures order 12345678 awaits cancel reconciliation"
        );
    }

    #[rstest]
    #[case::status_only(false, "0.000", true)]
    #[case::required_side(true, "0.000", false)]
    #[case::missing_fill(false, "0.001", false)]
    #[tokio::test]
    async fn test_query_order_without_position_side(
        #[case] use_position_ids: bool,
        #[case] executed: &str,
        #[case] accepted: bool,
        #[values(false, true)] conditional: bool,
    ) {
        use axum::{Json, routing::get};
        use serde_json::{Value, json};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, _) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));
        Arc::make_mut(&mut client.config).use_position_ids = use_position_ids;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        client
            .http_client
            .cache_reconciliation_instrument(instrument);
        let mut raw: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        raw["symbol"] = json!("ETHUSDT");
        raw["executedQty"] = json!(executed);
        raw.as_object_mut().unwrap().remove("positionSide");
        let trades = Arc::new(AtomicUsize::new(0));
        let hits = trades.clone();

        let mut algo: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/algo_order_response.json",
        ))
        .unwrap();
        algo["symbol"] = json!("ETHUSDT");
        algo["clientAlgoId"] = json!("testOrder123");
        algo["actualQty"] = json!(executed);

        if executed == "0.000" {
            algo["algoStatus"] = json!("NEW");
            algo["actualOrderId"] = Value::Null;
            algo["triggerTime"] = json!(0);
        }

        algo.as_object_mut().unwrap().remove("positionSide");

        let app = axum::Router::new()
            .route(
                "/fapi/v1/order",
                get(move || async move {
                    if conditional {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            Json(json!({"code":-2013,"msg":"Order does not exist."})),
                        );
                    }

                    (axum::http::StatusCode::OK, Json(raw))
                }),
            )
            .route("/fapi/v1/algoOrder", get(move || async move { Json(algo) }))
            .route(
                "/fapi/v1/userTrades",
                get(move || async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    Json(json!([]))
                }),
            );

        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cid = ClientOrderId::from("testOrder123");
        client
            .query_order(QueryOrder::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from("TEST-001"),
                instrument_id,
                cid,
                None,
                UUID4::new(),
                client.clock.get_time_ns(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        if accepted {
            let ExecutionEvent::Report(ExecutionReport::Order(report)) = rx.try_recv().unwrap()
            else {
                panic!("Expected order status");
            };

            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert_eq!(report.venue_position_id, None);
        }

        assert_eq!(trades.load(Ordering::Relaxed), 0);
        assert!(rx.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_query_order_defers_lagging_child(#[values(true, false)] use_position_ids: bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, cache) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));
        Arc::make_mut(&mut client.config).use_position_ids = use_position_ids;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        client
            .http_client
            .cache_reconciliation_instrument(instrument);
        let cid = ClientOrderId::from("test-algo-order-2");
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("4500.00"))
            .quantity(Quantity::from("0.001"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, client.core.account_id);

        let command = QueryOrder::new(
            order.trader_id(),
            Some(*BINANCE_CLIENT_ID),
            order.strategy_id(),
            instrument_id,
            cid,
            None,
            UUID4::new(),
            client.clock.get_time_ns(),
            Some(Params::new(
                [(
                    BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM.to_string(),
                    Value::Bool(true),
                )]
                .into(),
            )),
            None,
            None,
        );

        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&submitted).unwrap();
        let mut algo: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/algo_order_response.json",
        ))
        .unwrap();
        algo["symbol"] = Value::from("ETHUSDT");
        let mut child: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        child["symbol"] = Value::from("ETHUSDT");
        child["orderId"] = Value::from(987_654_321);
        let requests = Arc::new(AtomicUsize::new(0));
        let hits = requests.clone();
        let open_algo = algo.clone();
        let open_child = child.clone();
        let app = axum::Router::new()
            .route(
                "/fapi/v1/openOrders",
                get(move || async move { Json([open_child]) }),
            )
            .route(
                "/fapi/v1/openAlgoOrders",
                get(move || async move { Json([open_algo]) }),
            )
            .route("/fapi/v1/algoOrder", get(move || async move { Json(algo) }))
            .route(
                "/fapi/v1/order",
                get(move || async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    Json(child)
                }),
            );

        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bulk = client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                command.ts_init,
                true,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await;
        let single = client
            .generate_order_status_report(&GenerateOrderStatusReport::new(
                UUID4::new(),
                command.ts_init,
                Some(instrument_id),
                Some(cid),
                None,
                command.params.clone(),
                None,
                None,
            ))
            .await;
        client.query_order(command).unwrap();
        wait_for_spawned_tasks(&client).await;
        let expected = "Binance Futures child 987654321 execution lags its conditional order";
        assert_eq!(bulk.unwrap_err().to_string(), expected);
        assert_eq!(single.unwrap_err().to_string(), expected);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        assert!(rx.is_empty());
    }

    #[rstest]
    #[case::parent_only(false, false, false, "LONG", false, false)]
    #[case::amended_child(true, true, false, "LONG", false, false)]
    #[case::missing_size(true, false, true, "BOTH", false, false)]
    #[case::hedge_close(true, false, true, "SHORT", false, false)]
    #[case::wrong_side(true, false, false, "SHORT", false, false)]
    #[case::conflicting_child(true, false, false, "LONG", true, false)]
    #[case::confirmed_child(true, false, false, "LONG", false, false)]
    #[case::stream_bound_child(true, false, false, "LONG", false, true)]
    #[tokio::test]
    async fn test_query_order_requires_current_child(
        #[case] child: bool,
        #[case] amend: bool,
        #[case] reduce_only: bool,
        #[case] position_side: &str,
        #[case] conflict: bool,
        #[case] stream_bound: bool,
    ) {
        use axum::{Json, http::StatusCode, routing::get};
        use serde_json::{Value, json};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, cache) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        Arc::make_mut(&mut client.config).use_position_ids = false;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        client
            .http_client
            .cache_reconciliation_instrument(instrument);
        let cid = ClientOrderId::from("test-algo-order-2");
        let parent = VenueOrderId::from("123456789");
        let qty = Quantity::from("0.001");
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("4500.00"))
            .quantity(qty)
            .reduce_only(reduce_only)
            .build();

        let command = QueryOrder::new(
            order.trader_id(),
            Some(*BINANCE_CLIENT_ID),
            order.strategy_id(),
            instrument_id,
            cid,
            Some(parent),
            UUID4::new(),
            client.clock.get_time_ns(),
            Some(Params::new(
                [(
                    BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM.to_string(),
                    json!(true),
                )]
                .into(),
            )),
            None,
            None,
        );

        let accepted = TestOrderEventStubs::accepted(&order, client.core.account_id, parent);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        let order = cache.borrow_mut().update_order(&accepted).unwrap();
        let state = client.dispatch_state.clone();
        state.restore_order(&order, None, 2);

        let promoted = VenueOrderId::from("444444444");

        if conflict || stream_bound {
            state.insert_algo_order_id(cid, parent);
        }

        if stream_bound {
            assert_eq!(
                state.promote_algo_order_id(cid, VenueOrderId::from("987654321")),
                Some(true)
            );
        }

        let mut algo: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/algo_order_response.json",
        ))
        .unwrap();
        algo["positionSide"] = json!(if reduce_only { position_side } else { "LONG" });
        algo["reduceOnly"] = json!(reduce_only && position_side == "BOTH");
        algo["symbol"] = json!("ETHUSDT");
        algo["triggerPrice"] = json!("4500.00");
        algo["actualOrderId"] = json!(child.then_some("987654321"));
        let mut fill: Value =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        fill["symbol"] = json!("ETHUSDT");
        fill["positionSide"] = json!(position_side);
        fill["orderId"] = json!(if child { 987_654_321 } else { 123_456_789 });
        let requests = Arc::new(AtomicUsize::new(0));
        let hits = requests.clone();
        let trade_requests = Arc::new(AtomicUsize::new(0));
        let trade_hits = trade_requests.clone();

        let cancels = Arc::new(AtomicUsize::new(0));
        let cancel_hits = cancels.clone();
        let open = algo.clone();
        let mut other = algo.clone();
        other["algoId"] = json!(456_789);
        other["clientAlgoId"] = json!("unrelated");
        other["algoStatus"] = json!("NEW");
        other["actualOrderId"] = Value::Null;
        other["actualQty"] = json!("0");

        let app = axum::Router::new()
            .route("/fapi/v1/openOrders", get(|| async { Json(json!([])) }))
            .route(
                "/fapi/v1/openAlgoOrders",
                get(move || async move { Json([open, other]) }),
            )
            .route(
                "/fapi/v1/algoOrder",
                get(move || async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    Json(algo)
                }),
            )
            .route(
                "/fapi/v1/order",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"code":-2013,"msg":"Order does not exist."})),
                    )
                })
                .delete(move || async move {
                    cancel_hits.fetch_add(1, Ordering::Relaxed);
                    StatusCode::BAD_REQUEST
                }),
            )
            .route(
                "/fapi/v1/userTrades",
                get(move || async move {
                    trade_hits.fetch_add(1, Ordering::Relaxed);

                    if conflict {
                        assert_eq!(state.promote_algo_order_id(cid, promoted), Some(true));
                    }

                    if amend {
                        state.record_order_update(
                            cid,
                            parent,
                            qty,
                            Price::zero(2),
                            Some(Price::from("4510.00")),
                        );
                    }

                    Json([fill])
                }),
            );

        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let bulk = client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                command.ts_init,
                true,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await;

        let status = GenerateOrderStatusReport::new(
            UUID4::new(),
            command.ts_init,
            Some(instrument_id),
            Some(cid),
            Some(parent),
            command.params.clone(),
            None,
            None,
        );

        let task = client.generate_order_status_report_task(&status).unwrap();

        tokio::spawn(task.collection).await.unwrap();
        let result = (task.finish)();
        client.query_order(command.clone()).unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_eq!(requests.load(Ordering::Relaxed), 2);
        let bulk = bulk.unwrap();
        assert_eq!(bulk.len(), 1 + usize::from(child && !reduce_only));
        assert_eq!(
            bulk.last().unwrap().venue_order_id,
            VenueOrderId::from("456789")
        );
        assert_eq!(result.is_ok(), child && !reduce_only);
        assert_eq!(
            trade_requests.load(Ordering::Relaxed),
            usize::from(child && !reduce_only)
        );

        if conflict {
            assert_eq!(
                client.dispatch_state.promoted_algo_order_id(&cid),
                Some(promoted)
            );
        } else if child && !amend && !reduce_only && position_side == "LONG" {
            let ExecutionEvent::Order(OrderEventAny::Updated(update)) = rx.try_recv().unwrap()
            else {
                panic!("Expected child binding");
            };

            assert_eq!(update.venue_order_id, Some(VenueOrderId::from("987654321")));

            let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) =
                rx.try_recv().unwrap()
            else {
                panic!("Expected covering trade");
            };

            assert_eq!(report.venue_order_id, VenueOrderId::from("987654321"));
            assert_eq!(report.venue_position_id, None);
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].venue_position_id, None);
            assert_eq!(fills[0].trade_id, TradeId::from("12345678"));

            // Another order can claim the child before the cache applies the queued update
            let child_id = report.venue_order_id;
            let regular = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from("OWNER-1"))
                .price(Price::from("4600.00"))
                .quantity(qty)
                .build();
            let accepted =
                TestOrderEventStubs::accepted(&regular, client.core.account_id, child_id);
            cache
                .borrow_mut()
                .add_order(regular, None, Some(*BINANCE_CLIENT_ID), false)
                .unwrap();
            cache.borrow_mut().update_order(&accepted).unwrap();
            let err = cache
                .borrow_mut()
                .update_order(&OrderEventAny::Updated(update))
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("already owned by client order OWNER-1")
            );

            let command_id = UUID4::new();
            client
                .cancel_order(CancelOrder::new(
                    order.trader_id(),
                    Some(*BINANCE_CLIENT_ID),
                    order.strategy_id(),
                    instrument_id,
                    cid,
                    Some(parent),
                    command_id,
                    client.clock.get_time_ns(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            wait_for_spawned_tasks(&client).await;
            assert_eq!(cancels.load(Ordering::Relaxed), 0);
            assert!(!client.dispatch_state.cancels_unresolved.contains(&cid));

            let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = rx.try_recv().unwrap()
            else {
                panic!("Expected local cancel denial");
            };

            assert_eq!(denied.client_order_id, cid);
            assert_eq!(denied.venue_order_id, Some(parent));
            assert_eq!(denied.account_id, Some(client.core.account_id));
            assert_eq!(denied.causation_id, Some(command_id));
            assert_eq!(denied.instrument_id, instrument_id);
            assert_eq!(denied.strategy_id, order.strategy_id());
            assert_eq!(denied.trader_id, client.core.trader_id);
            assert_eq!(
                denied.reason.as_str(),
                "Venue order ID 987654321 belongs to another order"
            );
            assert_eq!(denied.ts_event, denied.ts_init);

            let owner = ClientOrderId::from("OWNER-1");
            let regular = cache.borrow().order_owned(&owner).unwrap();
            let canceled =
                TestOrderEventStubs::canceled(&regular, client.core.account_id, Some(child_id));
            cache.borrow_mut().update_order(&canceled).unwrap();
            cache.borrow_mut().purge_order(owner, false).unwrap();
            assert_eq!(cache.borrow().client_order_id(&child_id), None);

            client.query_order(command).unwrap();
            wait_for_spawned_tasks(&client).await;

            let ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) = rx.try_recv().unwrap()
            else {
                panic!("Expected child binding before retrying the fills");
            };

            let updated = cache.borrow_mut().update_order(&event).unwrap();
            assert_eq!(updated.venue_order_id(), Some(child_id));

            let ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills)) =
                rx.try_recv().unwrap()
            else {
                panic!("Expected retry of missed fills");
            };

            assert_eq!(fills[0].venue_order_id, child_id);
        }

        assert!(rx.is_empty());
    }

    #[rstest]
    fn test_recover_expired_close_quantity() {
        let (mut client, cache) = test_execution_client("http://127.0.0.1:1".to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let account = client.core.account_id;
        let parent = VenueOrderId::from("800");
        let child = VenueOrderId::from("801");
        let mut order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE"))
            .trigger_price(Price::from("4500.00"))
            .quantity(Quantity::from("0.001"))
            .reduce_only(true)
            .build();
        let cid = order.client_order_id();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, child))
            .unwrap();
        let state = &client.dispatch_state;
        state.restore_order(&order, None, 2);
        state.mark_terminal_status_pending(cid, order.strategy_id(), Some(order.quantity()));
        state.cleanup_terminal_with_algo_order(cid, order.instrument_id(), parent, Some(child));

        let expired = OrderExpired::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            cid,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(child),
            Some(account),
            None,
        );

        order.apply(OrderEventAny::Expired(expired)).unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();

        let command = GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(order.instrument_id()),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let candidates = client.fill_order_candidates(&command);
        assert_eq!(candidates.pending.len(), 1);
        assert_eq!(
            candidates.pending[0].lookup,
            BinanceFuturesAlgoLookup::ChildId(child)
        );
        assert!(candidates.pending[0].requires_quantity);
        assert!(!candidates.bound.contains(&child));
        let raw: BinanceFuturesOrder = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        let mut report = raw
            .to_order_status_report(
                account,
                order.instrument_id(),
                2,
                3,
                false,
                UnixNanos::default(),
            )
            .unwrap();
        report.venue_order_id = child;
        report.client_order_id = Some(cid);
        report.order_status = OrderStatus::Expired;
        report.filled_qty = Quantity::from("0.003");
        report.quantity = Quantity::from("0.004");
        report.reduce_only = true;

        let trade: BinanceUserTrade =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        let mut fill = trade
            .to_fill_report(
                account,
                order.instrument_id(),
                2,
                3,
                Currency::USDT(),
                UnixNanos::default(),
            )
            .unwrap();
        fill.venue_order_id = child;
        fill.last_qty = Quantity::from("0.003");

        let batch = || CollectedFillReports {
            reports: vec![fill.clone()],
            ..Default::default()
        };

        let error = batch()
            .finish(&client.core, &client.emitter, state)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Binance Futures fill may belong to an unresolved submitted order"
        );
        assert!(rx.is_empty());

        prepare_recovered_order(
            state,
            &client.emitter,
            &order,
            &report,
            Some(parent),
            None,
            FillRecovery::Query(None),
        )
        .unwrap();

        let ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) = rx.try_recv().unwrap()
        else {
            panic!("Expected confirmed child quantity");
        };

        let order = cache.borrow_mut().update_order(&event).unwrap();
        let fills = batch()
            .finish(&client.core, &client.emitter, state)
            .unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].client_order_id, Some(cid));
        assert_eq!(fills[0].venue_order_id, child);
        assert_eq!(order.status(), OrderStatus::Expired);
        assert_eq!(order.venue_order_id(), Some(child));
        assert_eq!(order.quantity(), Quantity::from("0.004"));
        assert!(!state.has_terminal_qty_pending(&cid));
        assert!(rx.is_empty());
    }

    #[rstest]
    #[case::invalid_size(
        Some("SHORT"),
        "invalid",
        "Binance Futures reduce-only fill has no matching-engine quantity"
    )]
    #[case::missing_side(
        None,
        "invalid",
        "Binance Futures reduce-only fill has no matching-engine quantity"
    )]
    #[case::undersized(
        Some("SHORT"),
        "0.001",
        "Binance Futures filled quantity exceeds order quantity for 987654321"
    )]
    #[tokio::test]
    async fn test_hedge_close_rejects_invalid_child_size_without_parent_side(
        #[case] side: Option<&str>,
        #[case] quantity: &str,
        #[case] expected: &str,
    ) {
        use axum::{Json, routing::get};
        use serde_json::{Value, json};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, _) =
            test_execution_client(format!("http://{}", listener.local_addr().unwrap()));

        if side.is_none() {
            Arc::make_mut(&mut client.config).use_position_ids = false;
        }

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        client
            .http_client
            .cache_reconciliation_instrument(instrument.clone());
        let mut algo: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/algo_order_response.json",
        ))
        .unwrap();
        algo["symbol"] = json!("ETHUSDT");
        algo["reduceOnly"] = json!(false);
        algo.as_object_mut().unwrap().remove("positionSide");
        let mut actual: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        actual["symbol"] = json!("ETHUSDT");
        actual["orderId"] = json!(987_654_321);
        actual["positionSide"] = json!(side);
        actual["origQty"] = json!(quantity);
        actual["executedQty"] = json!("0.002");
        actual["status"] = json!("FILLED");
        let app = axum::Router::new()
            .route("/fapi/v1/algoOrder", get(move || async move { Json(algo) }))
            .route("/fapi/v1/order", get(move || async move { Json(actual) }));

        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cid = ClientOrderId::from("test-algo-order-2");
        let parent = VenueOrderId::from("123456789");
        let params = order_query_params(instrument.id(), Some(cid), Some(parent)).unwrap();
        let err = client
            .report_client()
            .request_order_status(
                &instrument,
                params,
                Some(cid),
                Some(parent),
                BinanceFuturesAlgoLookup::AlgoId,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), expected);
    }

    #[rstest]
    #[case::buy_short(
        "SHORT",
        "LONG",
        "BUY",
        "Binance Futures conditional order position side mismatch"
    )]
    #[case::buy_long(
        "LONG",
        "SHORT",
        "BUY",
        "Binance Futures conditional order position side mismatch"
    )]
    #[case::sell_child(
        "LONG",
        "LONG",
        "SELL",
        "actual order side mismatch: expected Buy, was Sell"
    )]
    fn test_algo_report_rejects_conflicting_position_sides(
        #[case] parent: &str,
        #[case] child: &str,
        #[case] side: &str,
        #[case] expected: &str,
    ) {
        use serde_json::{Value, json};

        let mut algo: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/algo_order_response.json",
        ))
        .unwrap();
        let mut actual: Value = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        algo["positionSide"] = json!(parent);
        actual["orderId"] = json!(987_654_321);
        actual["positionSide"] = json!(child);
        actual["side"] = json!(side);

        let result = BinanceFuturesAlgoOrderQueryResult {
            algo: serde_json::from_value(algo).unwrap(),
            actual: Some(serde_json::from_value(actual).unwrap()),
        };

        let error = create_algo_order_status_report_with_coverage(
            &result,
            AccountId::from("BINANCE-001"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            2,
            3,
            false,
            false,
            UnixNanos::default(),
            None,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::queued_round_trip(&["8", "10"], false)]
    #[case::queued_at_terminal(&["8"], true)]
    fn test_limit_amendment_waits_for_last_published_event(
        #[case] quantities: &[&str],
        #[case] terminal: bool,
    ) {
        let (mut client, _) = test_execution_client("http://127.0.0.1:1".to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut order = accepted_reduce_only_limit(&client);
        let cid = order.client_order_id();
        let venue_id = order.venue_order_id().unwrap();
        let state = &client.dispatch_state;
        let initial = state.current_order_update(&cid);

        for &qty in quantities {
            let update = limit_amendment(&order, venue_id, qty, "2301.70");
            state.record_order_update(cid, venue_id, update.quantity, update.price.unwrap(), None);
            state
                .try_send_order_update(&client.emitter, update, update.ts_event)
                .unwrap();
        }

        if terminal {
            state.cleanup_terminal(cid);
        }

        assert!(state.has_pending_limit_update(&order));
        assert_ne!(state.current_order_update(&cid), initial);

        for (index, &qty) in quantities.iter().enumerate() {
            let ExecutionEvent::Order(event) = rx.try_recv().unwrap() else {
                panic!("Expected amendment")
            };

            order.apply(event).unwrap();
            assert_eq!(order.quantity(), Quantity::from(qty));
            assert_eq!(
                state.has_pending_limit_update(&order),
                index + 1 < quantities.len()
            );
        }

        assert!(rx.is_empty());
    }

    #[rstest]
    #[case::reconciled(100, true, true)]
    #[case::queued(200, false, false)]
    #[case::newer_stream(300, true, false)]
    fn test_sync_reconciled_limit_respects_published_amendment(
        #[case] published_ms: u64,
        #[case] applied: bool,
        #[case] sync: bool,
    ) {
        let (mut client, _) = test_execution_client("http://127.0.0.1:1".to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut order = accepted_reduce_only_limit(&client);
        let cid = order.client_order_id();
        let venue_id = order.venue_order_id().unwrap();
        let state = &client.dispatch_state;
        let mut published = limit_amendment(&order, venue_id, "8", "2310.00");
        published.ts_event = UnixNanos::from_millis(published_ms);
        state.record_order_update(
            cid,
            venue_id,
            published.quantity,
            published.price.unwrap(),
            None,
        );
        state
            .try_send_order_update(&client.emitter, published, published.ts_event)
            .unwrap();
        state.record_recovered_order(
            cid,
            &mut state.order_identities.get_mut(&cid).unwrap(),
            Some(&published),
            false,
        );

        let ExecutionEvent::Order(event) = rx.try_recv().unwrap() else {
            panic!("Expected the stream amendment");
        };

        if applied {
            order.apply(event).unwrap();
        }

        let mut reconciled = limit_amendment(&order, venue_id, "6", "2320.00");
        reconciled.reconciliation = true;
        reconciled.ts_event = UnixNanos::from_millis(200);
        order.apply(OrderEventAny::Updated(reconciled)).unwrap();
        state.sync_reconciled_limit(&order);

        let expected = if sync { reconciled } else { published };
        let identity = state.order_identities.get(&cid).unwrap();
        assert_eq!(identity.quantity, expected.quantity);
        assert_eq!(identity.price, expected.price);
        assert_eq!(state.current_order_update(&cid).1, Some(expected.event_id));
        assert_eq!(state.last_order_update_ts(&cid), Some(expected.ts_event));
        assert_eq!(state.has_pending_limit_update(&order), !applied);
        assert_eq!(
            state.record_order_update(
                cid,
                venue_id,
                expected.quantity,
                expected.price.unwrap(),
                None
            ),
            Some(false)
        );
        assert!(rx.is_empty());
    }

    #[rstest]
    #[case::closed_channel(false)]
    #[case::unapplied_event(true)]
    fn test_limit_amendment_requires_successful_publication(#[case] delivered: bool) {
        let (mut client, _) = test_execution_client("http://127.0.0.1:1".to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let mut order = accepted_reduce_only_limit(&client);
        let cid = order.client_order_id();
        let venue_id = order.venue_order_id().unwrap();
        let state = &client.dispatch_state;
        let update = limit_amendment(&order, venue_id, "8", "2301.70");

        if !delivered {
            rx.close();
        }

        state.record_order_update(cid, venue_id, update.quantity, update.price.unwrap(), None);
        let result = state.try_send_order_update(&client.emitter, update, update.ts_event);
        assert_eq!(result.is_ok(), delivered);
        assert_eq!(state.has_pending_limit_update(&order), delivered);

        if delivered {
            let _discarded = rx.try_recv().unwrap();
            let next = limit_amendment(&order, venue_id, "7", "2301.70");
            state.record_order_update(cid, venue_id, next.quantity, next.price.unwrap(), None);
            state
                .try_send_order_update(&client.emitter, next, next.ts_event)
                .unwrap();

            let ExecutionEvent::Order(event) = rx.try_recv().unwrap() else {
                panic!("Expected amendment")
            };

            order.apply(event).unwrap();
            assert_eq!(order.quantity(), Quantity::from("7"));
            assert!(!state.has_pending_limit_update(&order));
        }
    }

    fn accepted_reduce_only_limit(client: &BinanceFuturesExecutionClient) -> OrderAny {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE"))
            .quantity(Quantity::from("10"))
            .price(Price::from("2301.70"))
            .side(OrderSide::Buy)
            .reduce_only(true)
            .build();
        let venue_id = VenueOrderId::from("12345678");
        let accepted = TestOrderEventStubs::accepted(&order, client.core.account_id, venue_id);
        order.apply(accepted).unwrap();
        client.dispatch_state.restore_order(&order, None, 2);
        order
    }

    fn limit_amendment(
        order: &OrderAny,
        venue_id: VenueOrderId,
        qty: &str,
        price: &str,
    ) -> OrderUpdated {
        OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .quantity(Quantity::from(qty))
            .price(Price::from(price))
            .venue_order_id(venue_id)
            .account_id(order.account_id().unwrap())
            .event_id(UUID4::new())
            .build()
    }

    #[rstest]
    fn test_position_fill_defers_bound_limit_amendment() {
        let (mut client, cache) = test_execution_client("http://127.0.0.1:1".to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE"))
            .quantity(Quantity::from("0.002"))
            .price(Price::from("7100.50"))
            .side(OrderSide::Buy)
            .build();
        let cid = order.client_order_id();
        let venue_id = VenueOrderId::from("8886774");
        let accepted = TestOrderEventStubs::accepted(&order, client.core.account_id, venue_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        let order = cache.borrow_mut().update_order(&accepted).unwrap();
        let state = &client.dispatch_state;
        state.restore_order(&order, None, 2);
        let update = limit_amendment(&order, venue_id, "0.006", "7200.00");
        state.record_order_update(cid, venue_id, update.quantity, update.price.unwrap(), None);
        state
            .try_send_order_update(&client.emitter, update, update.ts_event)
            .unwrap();

        let trade: BinanceUserTrade =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        let mut fill = trade
            .to_fill_report(
                client.core.account_id,
                order.instrument_id(),
                2,
                3,
                Currency::USDT(),
                UnixNanos::default(),
            )
            .unwrap();
        fill.last_qty = order.quantity();

        let finish = |report| {
            CollectedFillReports {
                reports: vec![report],
                ..Default::default()
            }
            .finish(&client.core, &client.emitter, state)
        };

        let error = finish(fill.clone()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Binance Futures order {cid} awaits a cached amendment")
        );
        let mut unrelated = [fill.clone(), fill.clone(), fill.clone()];
        unrelated[0].account_id = AccountId::from("BINANCE-002");
        unrelated[1].instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
        unrelated[2].venue_order_id = VenueOrderId::from("8886775");

        for report in unrelated {
            assert_eq!(finish(report.clone()).unwrap(), vec![report]);
        }

        let ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) = rx.try_recv().unwrap()
        else {
            panic!("Expected the queued amendment");
        };

        let amended = cache.borrow_mut().update_order(&event).unwrap();
        assert_eq!(amended.quantity(), Quantity::from("0.006"));
        assert_eq!(finish(fill.clone()).unwrap(), vec![fill]);
        assert!(rx.is_empty());
    }

    #[rstest]
    #[case::price(Some(("2.75", "2310.00")), true, None)]
    #[case::quantity(Some(("2.50", "2301.70")), true, None)]
    #[case::bind(Some(("2.75", "2310.00")), false, None)]
    #[case::successive_resizes(None, true, None)]
    #[case::cache_only(None, true, Some(0))]
    #[case::newer_price(None, true, Some(1))]
    fn test_position_fill_defers_queued_amendment(
        #[case] queued: Option<(&str, &str)>,
        #[case] bound: bool,
        #[case] since_amendment_ms: Option<u64>,
    ) {
        let (mut client, cache) = test_execution_client("http://127.0.0.1:1".to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE"))
            .quantity(Quantity::from("2.75"))
            .price(Price::from("2301.70"))
            .side(OrderSide::Buy)
            .reduce_only(true)
            .build();
        let cid = order.client_order_id();
        let venue_id = VenueOrderId::from("12345678");
        let initial = if bound {
            TestOrderEventStubs::accepted(&order, client.core.account_id, venue_id)
        } else {
            TestOrderEventStubs::submitted(&order, client.core.account_id)
        };

        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        let order = cache.borrow_mut().update_order(&initial).unwrap();
        let state = &client.dispatch_state;
        state.restore_order(&order, None, 2);
        let raw: BinanceFuturesOrder = serde_json::from_str(&load_fixture_string(
            "futures/http_json/order_response.json",
        ))
        .unwrap();
        let mut status = raw
            .to_order_status_report(
                client.core.account_id,
                order.instrument_id(),
                2,
                3,
                false,
                UnixNanos::default(),
            )
            .unwrap();
        status.client_order_id = Some(cid);
        status.reduce_only = true;
        status.price = since_amendment_ms.map(|_| Price::from("2311.80"));
        let trade: BinanceUserTrade =
            serde_json::from_str(&load_fixture_string("futures/http_json/user_trade.json"))
                .unwrap();
        let mut fill = trade
            .to_fill_report(
                client.core.account_id,
                order.instrument_id(),
                2,
                3,
                Currency::USDT(),
                UnixNanos::default(),
            )
            .unwrap();
        fill.venue_order_id = venue_id;

        let batch = |qty| {
            let mut status = status.clone();
            status.quantity = qty;

            CollectedFillReports {
                identities: [(venue_id, (status, None))].into_iter().collect(),
                reports: vec![fill.clone()],
                ..Default::default()
            }
        };

        if let Some((quantity, price)) = queued {
            let update = limit_amendment(&order, venue_id, quantity, price);
            state.record_order_update(cid, venue_id, update.quantity, update.price.unwrap(), None);
            state
                .try_send_order_update(&client.emitter, update, update.ts_event)
                .unwrap();
            assert!(
                matches!(rx.try_recv(), Ok(ExecutionEvent::Order(OrderEventAny::Updated(event))) if event.event_id == update.event_id)
            );

            for qty in [order.quantity(), Quantity::from("2.000")] {
                let err = batch(qty)
                    .finish(&client.core, &client.emitter, state)
                    .unwrap_err();
                assert!(rx.is_empty());
                assert_eq!(
                    err.to_string(),
                    format!("Binance Futures order {cid} awaits a cached amendment")
                );
            }

            return;
        }

        let price = if let Some(elapsed) = since_amendment_ms {
            let mut amended = limit_amendment(&order, venue_id, "2.50", "2309.10");
            amended.ts_event = status.ts_last - DurationNanos::from_millis(elapsed);
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Updated(amended))
                .unwrap();
            Some(Price::from(if elapsed == 0 {
                "2309.10"
            } else {
                "2311.80"
            }))
        } else {
            order.price()
        };

        for qty in [Quantity::from("2.000"), Quantity::from("1.500")] {
            let error = batch(qty)
                .finish(&client.core, &client.emitter, state)
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Binance Futures fill awaits order reconciliation"
            );

            let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) = rx.try_recv().unwrap()
            else {
                panic!("Expected resize")
            };

            let retry = batch(qty)
                .finish(&client.core, &client.emitter, state)
                .unwrap_err();
            assert_eq!(
                retry.to_string(),
                format!("Binance Futures order {cid} awaits a cached amendment")
            );
            assert!(rx.is_empty());
            let resized = cache.borrow_mut().update_order(&update).unwrap();
            assert_eq!(resized.quantity(), qty);
            assert_eq!(resized.price(), price);
            let binding = state.order_identities.get(&cid).unwrap();
            assert_eq!(binding.price, price);
            assert_eq!(binding.quantity, qty);
            assert_eq!(
                state.record_order_update(cid, venue_id, qty, price.unwrap(), None),
                Some(false)
            );
        }

        let assert_stale = |qty| {
            let error = batch(qty)
                .finish(&client.core, &client.emitter, state)
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Binance Futures quantity is stale for {cid}")
            );
            assert!(rx.is_empty());
        };

        assert_stale(Quantity::from("2.000"));
        assert_stale(Quantity::from("1.750"));

        let mut amended = limit_amendment(&order, venue_id, "3.000", "2301.70");
        amended.ts_event = status.ts_last;
        let cached = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(amended))
            .unwrap();
        assert_eq!(cached.quantity(), Quantity::from("3.000"));
        assert_stale(order.quantity());
        assert_stale(Quantity::from("1.500"));

        status.quantity = order.quantity();
        status.filled_qty = Quantity::from("1.000");
        status.order_status = OrderStatus::PartiallyFilled;
        let error = validate_recovery_quantity(&cached, &status).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Binance Futures quantity is stale for {cid}")
        );

        status.filled_qty = status.quantity;
        status.order_status = OrderStatus::Filled;
        validate_recovery_quantity(&cached, &status).unwrap();

        status.quantity = Quantity::from("4.000");
        status.filled_qty = status.quantity;
        validate_recovery_quantity(&cached, &status).unwrap();

        status.ts_last -= DurationNanos::from_millis(1);
        let error = validate_recovery_quantity(&cached, &status).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Binance Futures quantity is stale for {cid}")
        );

        let mut amended = cached;
        let start = status.ts_last;

        for (qty, transaction) in [("3.100", 99), ("3.200", 100)] {
            let mut update = limit_amendment(&amended, venue_id, qty, "2301.70");
            update.ts_event = start + DurationNanos::from_millis(transaction);
            amended.apply(OrderEventAny::Updated(update)).unwrap();
        }

        status.ts_last = start + DurationNanos::from_millis(101);
        validate_recovery_quantity(&amended, &status).unwrap();
        status.ts_last = start + DurationNanos::from_millis(99);
        let error = validate_recovery_quantity(&amended, &status).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Binance Futures quantity is stale for {cid}")
        );
    }

    struct MockVenueHits {
        batch: Arc<AtomicUsize>,
        algo_cancel: Arc<AtomicUsize>,
        cancel_all: Arc<AtomicUsize>,
    }

    async fn start_batch_reject_server() -> (String, MockVenueHits) {
        let batch_hits = Arc::new(AtomicUsize::new(0));
        let batch_hits_clone = batch_hits.clone();
        let algo_hits = Arc::new(AtomicUsize::new(0));
        let algo_hits_clone = algo_hits.clone();
        let cancel_all_hits = Arc::new(AtomicUsize::new(0));
        let cancel_all_hits_clone = cancel_all_hits.clone();

        let app = axum::Router::new()
            .route(
                "/fapi/v1/batchOrders",
                axum::routing::delete(
                    move |axum::extract::Query(params): axum::extract::Query<
                        HashMap<String, String>,
                    >| {
                        let hits = batch_hits_clone.clone();
                        async move {
                            hits.fetch_add(1, Ordering::Relaxed);

                            let count = ["orderIdList", "origClientOrderIdList"]
                                .into_iter()
                                .filter_map(|key| params.get(key))
                                .filter_map(|value| {
                                    serde_json::from_str::<Vec<serde_json::Value>>(value).ok()
                                })
                                .map(|values| values.len())
                                .sum::<usize>()
                                .max(1);

                            let errors = (0..count)
                                .map(|_| {
                                    serde_json::json!({"code": -2011, "msg": "Unknown order sent"})
                                })
                                .collect::<Vec<_>>();

                            axum::Json(errors)
                        }
                    },
                ),
            )
            .route(
                "/fapi/v1/algoOrder",
                axum::routing::delete(move || {
                    let hits = algo_hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);

                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(
                                serde_json::json!({"code": -2011, "msg": "Unknown algo order sent"}),
                            ),
                        )
                    }
                }),
            )
            .route(
                "/fapi/v1/order",
                axum::routing::delete(|| async {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(
                            serde_json::json!({"code": -2011, "msg": "Unknown order sent"}),
                        ),
                    )
                }),
            )
            .route(
                "/fapi/v1/allOpenOrders",
                axum::routing::delete(move || {
                    let hits = cancel_all_hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);

                        axum::Json(serde_json::json!({"code": 200, "msg": "success"}))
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
                batch: batch_hits,
                algo_cancel: algo_hits,
                cancel_all: cancel_all_hits,
            },
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "test helper takes one cohesive set of order construction inputs"
    )]
    fn add_open_order(
        cache: &Rc<RefCell<Cache>>,
        account_id: AccountId,
        index: usize,
        instrument_id: InstrumentId,
        owner: &str,
        side: OrderSide,
        order_type: OrderType,
        open: bool,
    ) -> OrderAny {
        let client_order_id = ClientOrderId::from(format!("O-CANCEL-ALL-{index}"));
        let mut builder = OrderTestBuilder::new(order_type);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .strategy_id(StrategyId::from(owner))
            .side(side)
            .quantity(Quantity::from("1"))
            .price(Price::from("10000.00"))
            .trigger_price(Price::from("9900.00"))
            .build();
        let venue_order_id = VenueOrderId::from(format!("{}", 1000 + index));
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        let order = cache.borrow_mut().update_order(&accepted).unwrap();
        if !open {
            let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
            cache.borrow_mut().update_order(&canceled).unwrap();
        }

        order
    }

    #[derive(Clone, Copy)]
    enum CancelRoute {
        Single,
        Batch,
        All,
        AllBySide,
    }

    fn add_cancel_race_order(cache: &Rc<RefCell<Cache>>, account_id: AccountId) -> OrderAny {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("RACE-079"))
            .strategy_id(StrategyId::from("CANCEL-RACE-079"))
            .instrument_id(InstrumentId::from("XAUUSDT-PERP.BINANCE"))
            .client_order_id(ClientOrderId::from("O-TERMINAL-079"))
            .quantity(Quantity::from("2.75"))
            .price(Price::from("2301.70"))
            .build();
        let venue_id = VenueOrderId::from("703247");
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap()
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_rejects_foreign_id_before_algo_routing(
        #[values("703247", "0703247", "+703247")] supplied: &str,
    ) {
        let (url, hits) = start_batch_reject_server().await;
        let (mut client, cache) = test_execution_client(url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let other = add_cancel_race_order(&cache, client.core.account_id);
        let stop = add_open_order(
            &cache,
            client.core.account_id,
            1,
            other.instrument_id(),
            "STOP-001",
            OrderSide::Buy,
            OrderType::StopMarket,
            true,
        );
        let id = UUID4::new();
        client
            .cancel_order(CancelOrder::new(
                stop.trader_id(),
                Some(*BINANCE_CLIENT_ID),
                stop.strategy_id(),
                stop.instrument_id(),
                stop.client_order_id(),
                Some(VenueOrderId::from(supplied)),
                id,
                client.clock.get_time_ns(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;
        assert_eq!(hits.algo_cancel.load(Ordering::Relaxed), 0);

        let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = rx.try_recv().unwrap()
        else {
            panic!("Expected cancel denial")
        };

        assert_eq!(denied.causation_id, Some(id));
        assert_eq!(denied.client_order_id, stop.client_order_id());
        assert_eq!(denied.venue_order_id, Some(VenueOrderId::from(supplied)));
        assert!(rx.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_batch_cancel_denies_only_conflicting_owner(
        #[values("703247", "0703247", "+703247")] supplied: &str,
    ) {
        let (url, hits) = start_batch_reject_server().await;
        let (mut client, cache) = test_execution_client(url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);
        let order = add_cancel_race_order(&cache, client.core.account_id);

        let command = |cid| {
            CancelOrder::new(
                order.trader_id(),
                Some(*BINANCE_CLIENT_ID),
                order.strategy_id(),
                order.instrument_id(),
                cid,
                order.venue_order_id(),
                UUID4::new(),
                client.clock.get_time_ns(),
                None,
                None,
                None,
            )
        };

        let mut wrong = command(ClientOrderId::from("OTHER"));
        wrong.venue_order_id = Some(VenueOrderId::from(supplied));
        let valid = command(order.client_order_id());
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                valid.trader_id,
                valid.client_id,
                valid.strategy_id,
                valid.instrument_id,
                vec![wrong.clone(), valid.clone()],
                UUID4::new(),
                valid.ts_init,
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = rx.try_recv().unwrap()
        else {
            panic!("Expected local denial for a conflicting owner")
        };

        let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) = rx.try_recv().unwrap()
        else {
            panic!("Expected the venue response for the valid cancel")
        };

        assert_eq!(denied.client_order_id, wrong.client_order_id);
        assert_eq!(denied.venue_order_id, wrong.venue_order_id);
        assert_eq!(denied.causation_id, Some(wrong.command_id));
        assert_eq!(rejected.client_order_id, valid.client_order_id);
        assert_eq!(rejected.causation_id, Some(valid.command_id));
        assert_eq!(hits.batch.load(Ordering::Relaxed), 1);
        assert!(
            !client
                .dispatch_state
                .cancels_unresolved
                .contains(&wrong.client_order_id)
        );
        assert!(rx.is_empty());
    }

    #[rstest]
    #[case::single(CancelRoute::Single, true)]
    #[case::single_by_client_id(CancelRoute::Single, false)]
    #[case::batch(CancelRoute::Batch, true)]
    #[case::batch_by_client_id(CancelRoute::Batch, false)]
    #[case::all(CancelRoute::All, true)]
    #[case::all_by_side(CancelRoute::AllBySide, true)]
    #[tokio::test]
    async fn test_cancel_tracking_resolves_on_full_fill(
        #[case] route: CancelRoute,
        #[case] has_venue_id: bool,
        #[values(false, true)] fill_first: bool,
    ) {
        let (base_url, hits) = start_batch_reject_server().await;
        let (mut client, cache) = test_execution_client(base_url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let exchange_info: BinanceFuturesUsdExchangeInfo = serde_json::from_str(
            &load_fixture_string("futures/http_json/exchange_info_usdm.json"),
        )
        .unwrap();
        let raw_symbol = ustr::Ustr::from("XAUUSDT");
        let symbol = exchange_info
            .symbols
            .into_iter()
            .find(|symbol| symbol.symbol == raw_symbol)
            .unwrap();
        client
            .http_client
            .instruments_cache()
            .insert(symbol.symbol, BinanceFuturesInstrument::UsdM(symbol));

        let account_id = client.core.account_id;
        let order = add_cancel_race_order(&cache, account_id);
        let instrument_id = order.instrument_id();
        let cid = order.client_order_id();
        let venue_order_id = order.venue_order_id().unwrap();
        let state = &client.dispatch_state;
        state.restore_order(&order, None, 2);

        let command = CancelOrder::new(
            order.trader_id(),
            Some(*BINANCE_CLIENT_ID),
            order.strategy_id(),
            instrument_id,
            cid,
            has_venue_id.then_some(venue_order_id),
            UUID4::new(),
            UnixNanos::from(79105),
            None,
            None,
            None,
        );

        let cancel = || {
            match route {
                CancelRoute::Single => client.cancel_order(command.clone()),
                CancelRoute::Batch => client.batch_cancel_orders(BatchCancelOrders::new(
                    command.trader_id,
                    command.client_id,
                    command.strategy_id,
                    instrument_id,
                    vec![command.clone()],
                    command.command_id,
                    command.ts_init,
                    None,
                    None,
                    None,
                )),
                CancelRoute::All | CancelRoute::AllBySide => {
                    client.cancel_all_orders(CancelAllOrders::new(
                        command.trader_id,
                        command.client_id,
                        command.strategy_id,
                        instrument_id,
                        matches!(route, CancelRoute::AllBySide).then_some(OrderSide::Buy),
                        command.command_id,
                        command.ts_init,
                        None,
                        None,
                        None,
                    ))
                }
            }
            .unwrap();
        };

        let mut update: BinanceFuturesOrderUpdateMsg = serde_json::from_str(&load_fixture_string(
            "futures/user_data_json/order_update_trade_partial.json",
        ))
        .unwrap();
        update.order.symbol = raw_symbol;
        update.order.client_order_id = encode_broker_id(&cid, BINANCE_NAUTILUS_FUTURES_BROKER_ID);
        update.order.order_id = venue_order_id.as_str().parse().unwrap();
        update.order.original_qty = order.quantity().to_string();
        update.order.original_price = order.price().unwrap().to_string();
        update.order.last_filled_qty = "0.375".to_string();
        update.order.cumulative_filled_qty = "0.375".to_string();
        update.order.last_filled_price = "2297.60".to_string();
        update.order.trade_id = 770_318;

        let dispatch_fill = |msg: &BinanceFuturesOrderUpdateMsg| {
            dispatch_order_update(
                msg,
                &client.emitter,
                &client.http_client,
                account_id,
                client.product_type,
                client.clock,
                state,
                false,
                Decimal::new(4, 4),
                Currency::USDT(),
                false,
                false,
                &state.seen_trade_ids(),
            );
        };

        if !fill_first {
            cancel();
        }

        dispatch_fill(&update);
        assert_eq!(state.cancels_unresolved.contains(&cid), !fill_first);
        assert!(!state.is_terminal(&cid));

        update.order.order_status = BinanceOrderStatus::Filled;
        update.order.last_filled_qty = "2.375".to_string();
        update.order.cumulative_filled_qty = "2.750".to_string();
        update.order.last_filled_price = "2301.10".to_string();
        update.order.trade_id = 770_344;
        dispatch_fill(&update);

        if fill_first {
            // The fill is still queued, so cancel-all also sees an open order in the cache
            assert_eq!(
                cache.borrow().order(&cid).unwrap().status(),
                OrderStatus::Accepted
            );
            cancel();
        }

        wait_for_spawned_tasks(&client).await;

        assert!(state.is_terminal(&cid));
        assert!(!state.cancels_unresolved.contains(&cid));
        assert_eq!(
            hits.batch.load(Ordering::Relaxed),
            usize::from(matches!(route, CancelRoute::Batch | CancelRoute::AllBySide))
        );
        assert_eq!(
            hits.cancel_all.load(Ordering::Relaxed),
            usize::from(matches!(route, CancelRoute::All))
        );

        let mut fills = Vec::new();
        let mut rejections = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => fills.push((
                    fill.client_order_id,
                    fill.venue_order_id,
                    fill.trade_id,
                    fill.last_qty,
                    fill.last_px,
                )),
                ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                    rejections.push((
                        rejected.client_order_id,
                        rejected.venue_order_id,
                        rejected.causation_id,
                    ));
                }
                event => panic!("unexpected execution event: {event:?}"),
            }
        }

        assert_eq!(
            fills,
            [
                (
                    cid,
                    venue_order_id,
                    TradeId::from("770318"),
                    Quantity::from("0.375"),
                    Price::from("2297.60"),
                ),
                (
                    cid,
                    venue_order_id,
                    TradeId::from("770344"),
                    Quantity::from("2.375"),
                    Price::from("2301.10"),
                ),
            ],
        );

        if matches!(route, CancelRoute::All) {
            assert!(rejections.is_empty());
        } else {
            assert_eq!(
                rejections,
                [(cid, command.venue_order_id, Some(command.command_id))]
            );
        }
    }

    #[rstest]
    #[case::buy(Some(OrderSide::Buy), vec![0, 2])]
    #[case::sell(Some(OrderSide::Sell), vec![1, 3])]
    #[tokio::test]
    async fn test_cancel_all_orders_filters_by_side_and_preserves_owners(
        #[case] order_side: Option<OrderSide>,
        #[case] expected_indices: Vec<usize>,
    ) {
        let (base_url, hits) = start_batch_reject_server().await;
        let (mut client, cache) = test_execution_client(base_url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let other_instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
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
            orders.push(add_open_order(
                &cache,
                account_id,
                index,
                instrument,
                owner,
                side,
                OrderType::Limit,
                open,
            ));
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
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        // Rejections expose per-order ownership in the outcomes
        assert_eq!(hits.batch.load(Ordering::Relaxed), 1);
        assert_eq!(hits.algo_cancel.load(Ordering::Relaxed), 0);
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
    async fn test_cancel_all_orders_routes_algo_orders_individually() {
        let (base_url, hits) = start_batch_reject_server().await;
        let (mut client, cache) = test_execution_client(base_url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let account_id = client.core.account_id;

        // Two algo types cover the split; opposite-side algo must be ignored
        let algo_buy_owner_a = add_open_order(
            &cache,
            account_id,
            0,
            instrument_id,
            "S-001",
            OrderSide::Buy,
            OrderType::StopMarket,
            true,
        );
        let algo_buy_owner_b = add_open_order(
            &cache,
            account_id,
            1,
            instrument_id,
            "S-002",
            OrderSide::Buy,
            OrderType::StopLimit,
            true,
        );
        let regular_buy = add_open_order(
            &cache,
            account_id,
            2,
            instrument_id,
            "S-002",
            OrderSide::Buy,
            OrderType::Limit,
            true,
        );
        add_open_order(
            &cache,
            account_id,
            3,
            instrument_id,
            "S-001",
            OrderSide::Sell,
            OrderType::StopMarket,
            true,
        );

        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                Some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_eq!(hits.batch.load(Ordering::Relaxed), 1);
        assert_eq!(hits.algo_cancel.load(Ordering::Relaxed), 2);
        assert_eq!(hits.cancel_all.load(Ordering::Relaxed), 0);

        let mut actual = Vec::new();

        for _ in 0..3 {
            let event = rx.try_recv().expect("expected OrderCancelRejected event");
            match event {
                ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                    actual.push((rejected.client_order_id, rejected.strategy_id));
                }
                event => panic!("expected OrderCancelRejected, was {event:?}"),
            }
        }

        let mut expected = [algo_buy_owner_a, algo_buy_owner_b, regular_buy]
            .iter()
            .map(|order| (order.client_order_id(), order.strategy_id()))
            .collect::<Vec<_>>();

        actual.sort();
        expected.sort();

        assert_eq!(actual, expected);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_all_orders_with_side_and_empty_cache_sends_nothing() {
        let (base_url, hits) = start_batch_reject_server().await;
        let (mut client, _cache) = test_execution_client(base_url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(tx);

        client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from("S-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                Some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_spawned_tasks(&client).await;

        assert_eq!(hits.batch.load(Ordering::Relaxed), 0);
        assert_eq!(hits.algo_cancel.load(Ordering::Relaxed), 0);
        assert_eq!(hits.cancel_all.load(Ordering::Relaxed), 0);
        assert!(rx.try_recv().is_err());
        assert!(client.dispatch_state.pending_requests.is_empty());
    }
}
