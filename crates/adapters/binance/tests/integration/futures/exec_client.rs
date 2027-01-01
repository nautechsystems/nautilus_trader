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

//! Integration tests for the Binance Futures execution client.

use std::{
    cell::RefCell,
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc, Once,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension, Router,
    extract::{
        Query, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use log::{Level, LevelFilter, Log, Metadata, Record};
use nautilus_binance::{
    common::{
        consts::{
            BINANCE_CLIENT_ID, BINANCE_NAUTILUS_FUTURES_BROKER_ID, BINANCE_STATUS_UNKNOWN_CODE,
            BINANCE_UNEXPECTED_RESPONSE_CODE, BINANCE_VENUE,
        },
        encoder::encode_broker_id,
        enums::{BinanceEnvironment, BinanceMarginType, BinanceProductType},
        parse::{parse_coinm_instrument, parse_usdm_instrument},
        symbol::format_binance_symbol,
    },
    config::{BinanceExecutionClientConfig, BinanceInstrumentProviderConfig},
    factories::BinanceExecutionClientFactory,
    futures::{
        execution::{BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM, BinanceFuturesExecutionClient},
        http::{
            client::{BinanceFuturesHttpClient, BinanceRawFuturesHttpClient},
            models::{BinanceFuturesCoinExchangeInfo, BinanceFuturesUsdExchangeInfo},
        },
    },
};
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    clock::VirtualClock,
    enums::LogLevel,
    factories::ExecutionClientFactory,
    live::{
        get_runtime,
        runner::{replace_system_event_sender, set_exec_event_sender},
    },
    messages::{
        ExecutionEvent, SystemEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, ExecutionReport, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList, TradingCommand,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, Params, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    manager::{ExecutionManager, ExecutionManagerConfig, PositionFillReportPreparation},
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    enums::{
        AccountType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType,
        PositionSide, TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderEventAny, OrderFilled, OrderUpdated,
        order::spec::{
            OrderCancelRejectedSpec, OrderFilledSpec, OrderPendingCancelSpec,
            OrderPendingUpdateSpec, OrderRejectedSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId,
        TradeId, TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::currency_pair_btcusdt},
    orders::{
        LimitOrder, MarketIfTouchedOrder, Order, OrderAny, OrderList, OrderTestBuilder,
        StopLimitOrder, StopMarketOrder, TrailingStopMarketOrder, stubs::TestOrderEventStubs,
    },
    position::Position,
    reports::{ExecutionMassStatus, PositionStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_network::http::HttpClient;
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::json;

use self::CommandResponse::{AmbiguousFailure, DelayedSuccess, Success};
use crate::{execution_reconciliation, run_report_task};

const SEED_CLIENT_ORDER_ID: &str = "completed-seed";

fn has_auth_headers(headers: &HeaderMap) -> bool {
    headers.contains_key("x-mbx-apikey")
}

fn json_response(body: &serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [("content-type", "application/json")],
        json!({"code": -2015, "msg": "Invalid API-key"}).to_string(),
    )
        .into_response()
}

fn load_fixture(name: &str) -> serde_json::Value {
    let path = format!(
        "{}/test_data/futures/http_json/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let content = std::fs::read_to_string(&path).expect("Failed to read fixture");
    serde_json::from_str(&content).expect("Failed to parse fixture JSON")
}

fn exchange_info_response() -> serde_json::Value {
    load_fixture("exchange_info_usdm.json")
}

fn exchange_info_coinm_response() -> serde_json::Value {
    load_fixture("exchange_info_delivery_coinm.json")
}

#[derive(Clone, Copy, Debug)]
enum CommandResponse {
    Success,
    AmbiguousFailure,
    TransportFailure,
    DelayedSuccess,
    SuccessAfter(Duration),
    Throttled { status: u16 },
    BatchPerOrderReject { code: i64, msg: &'static str },
    VenueReject { code: i64, msg: &'static str },
}

#[derive(Clone, Copy)]
struct CommandResponses {
    submit: CommandResponse,
    completed_qty: &'static str,
    trade_qty: Option<&'static str>,
    algo_quantity: Option<&'static str>,
    omit_algo_position_side: bool,
    algo_side: Option<&'static str>,
    algo_executed_qty: Option<&'static str>,
    actual_order_query: CommandResponse,
    actual_order_status: &'static str,
    actual_order_orig_qty: Option<&'static str>,
    actual_order_reduce_only: bool,
    actual_order_client_id: Option<&'static str>,
    algo_order_query: bool,
    algo_order_response: CommandResponse,
    algo_order_after_regular: bool,
    algo_order_status: Option<&'static str>,
    invalid_actual_order: bool,
    cancel: CommandResponse,
    cancel_all: CommandResponse,
    modify: CommandResponse,
    batch_cancel: CommandResponse,
    algo_cancel: CommandResponse,
}

impl Default for CommandResponses {
    fn default() -> Self {
        Self {
            submit: CommandResponse::Success,
            completed_qty: "0.001",
            trade_qty: None,
            algo_quantity: None,
            omit_algo_position_side: false,
            algo_side: None,
            algo_executed_qty: None,
            actual_order_query: CommandResponse::Success,
            actual_order_status: "FILLED",
            actual_order_orig_qty: None,
            actual_order_reduce_only: false,
            actual_order_client_id: None,
            algo_order_query: false,
            algo_order_response: CommandResponse::Success,
            algo_order_after_regular: false,
            algo_order_status: None,
            invalid_actual_order: false,
            cancel: CommandResponse::Success,
            cancel_all: CommandResponse::Success,
            modify: CommandResponse::Success,
            batch_cancel: CommandResponse::Success,
            algo_cancel: CommandResponse::Success,
        }
    }
}

#[derive(Clone)]
struct CommandResponseState {
    responses: CommandResponses,
    request_count: Arc<AtomicUsize>,
    captured_queries: Option<CapturedQueries>,
    captured_ws_trading_messages: Option<CapturedWsTradingMessages>,
    report_fixture_mode: ReportFixtureMode,
    hedge_mode: bool,
}

#[derive(Clone)]
struct CapturedQuery {
    path: &'static str,
    query: HashMap<String, String>,
}

type CapturedQueries = Arc<parking_lot::Mutex<Vec<CapturedQuery>>>;
type CapturedWsTradingMessages = Arc<parking_lot::Mutex<Vec<serde_json::Value>>>;

#[derive(Clone, Copy, Debug)]
enum ReportFixtureMode {
    Closing,
    Completed,
    CompletedAlgo,
    CompletedAlgoMissingChild,
    HistoryFailure,
    ClosePosition,
    Delivery,
    Empty,
    FillsOnly,
    Gtd,
    HedgePositions,
    HedgePositionsEqual,
    HedgePositionsWithFills,
    HedgePositionsWithPartialFills,
    InvalidFill,
    InvalidPositions,
    PaginatedFills,
    PreBoundaryFill,
    Populated,
    MismatchedAlgoId,
    DirectAlgo,
}

fn record_query(state: &CommandResponseState, path: &'static str, query: HashMap<String, String>) {
    if let Some(captured_queries) = &state.captured_queries {
        captured_queries.lock().push(CapturedQuery { path, query });
    }
}

async fn handle_ws(ws: axum::extract::WebSocketUpgrade) -> Response {
    ws.on_upgrade(handle_ws_connection)
}

async fn handle_ws_connection(mut socket: WebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        if let Message::Text(text) = msg
            && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
            && parsed.get("method").and_then(|m| m.as_str()) == Some("SUBSCRIBE")
        {
            let id = parsed.get("id").and_then(|v| v.as_u64()).unwrap_or(1);
            let resp = json!({"result": null, "id": id});
            let _result = socket.send(Message::Text(resp.to_string().into())).await;
        }
    }
}

async fn handle_ws_trading(
    State(state): State<CommandResponseState>,
    ws: WebSocketUpgrade,
) -> Response {
    let captured_ws_trading_messages = state.captured_ws_trading_messages;
    let cancel_response = state.responses.cancel;
    let modify_response = state.responses.modify;
    ws.on_upgrade(move |socket| {
        handle_ws_trading_connection(
            socket,
            captured_ws_trading_messages,
            cancel_response,
            modify_response,
        )
    })
}

async fn handle_ws_trading_connection(
    mut socket: WebSocket,
    captured_ws_trading_messages: Option<CapturedWsTradingMessages>,
    cancel_response: CommandResponse,
    modify_response: CommandResponse,
) {
    while let Some(Ok(msg)) = socket.recv().await {
        let Message::Text(text) = msg else {
            continue;
        };

        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };

        let request_id = parsed.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let method = parsed.get("method").and_then(|v| v.as_str());

        if matches!(
            method,
            Some("order.place" | "order.cancel" | "order.modify")
        ) && let Some(captured) = &captured_ws_trading_messages
        {
            captured.lock().push(parsed.clone());
        }

        let response = match (method, cancel_response) {
            (Some("order.cancel"), CommandResponse::VenueReject { code, msg }) => json!({
                "id": request_id,
                "status": 400,
                "error": { "code": code, "msg": msg },
                "rateLimits": []
            }),
            (Some("order.place"), _) => {
                let mut order = load_fixture("order_response.json");
                order["clientOrderId"] = parsed
                    .get("params")
                    .and_then(|params| params.get("newClientOrderId"))
                    .cloned()
                    .unwrap_or_else(|| json!("testOrder123"));
                json!({
                    "id": request_id,
                    "status": 200,
                    "result": order,
                    "rateLimits": []
                })
            }
            (Some("order.cancel"), _)
                if parsed
                    .get("params")
                    .and_then(|params| params.get("orderId"))
                    .is_none() =>
            {
                let mut order = load_fixture("order_response.json");
                order["status"] = json!("CANCELED");
                order["clientOrderId"] = parsed
                    .get("params")
                    .and_then(|params| params.get("origClientOrderId"))
                    .cloned()
                    .unwrap_or_else(|| json!("testOrder123"));
                json!({
                    "id": request_id,
                    "status": 200,
                    "result": order,
                    "rateLimits": []
                })
            }
            (Some("order.cancel"), _) => json!({
                "id": request_id,
                "status": 400,
                "error": {
                    "code": -2011,
                    "msg": "Unknown order sent"
                },
                "rateLimits": []
            }),
            (Some("order.modify"), _) => match modify_response {
                CommandResponse::Success => json!({
                    "id": request_id,
                    "status": 200,
                    "result": amended_order_response(&parsed["params"]),
                    "rateLimits": []
                }),
                CommandResponse::VenueReject { code, msg } => json!({
                    "id": request_id,
                    "status": 400,
                    "error": { "code": code, "msg": msg },
                    "rateLimits": []
                }),
                _ => continue,
            },
            _ => continue,
        };

        let _result = socket
            .send(Message::Text(response.to_string().into()))
            .await;
    }
}

fn create_exec_test_router() -> Router {
    create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    })
}

fn create_exec_test_router_with_command_responses(state: CommandResponseState) -> Router {
    let trade_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 30_000;

    Router::new()
        .route("/fapi/v1/cooldown", post(handle_cooldown))
        .route("/fapi/v1/ping", get(|| async { json_response(&json!({})) }))
        .route("/dapi/v1/ping", get(|| async { json_response(&json!({})) }))
        .route(
            "/fapi/v1/exchangeInfo",
            get(|| async { json_response(&exchange_info_response()) }),
        )
        .route(
            "/dapi/v1/exchangeInfo",
            get(|| async { json_response(&exchange_info_coinm_response()) }),
        )
        .route("/fapi/v1/positionSide/dual", get(handle_hedge_mode_query))
        .route(
            "/fapi/v1/listenKey",
            post(handle_listen_key_create)
                .put(handle_listen_key_keepalive)
                .delete(handle_listen_key_close),
        )
        .route("/dapi/v1/positionSide/dual", get(handle_hedge_mode_query))
        .route(
            "/dapi/v1/listenKey",
            post(handle_listen_key_create)
                .put(handle_listen_key_keepalive)
                .delete(handle_listen_key_close),
        )
        .route("/fapi/v2/account", get(handle_account_query))
        .route("/dapi/v1/account", get(handle_account_query))
        .route("/fapi/v2/positionRisk", get(handle_position_risk_query))
        .route("/dapi/v1/positionRisk", get(handle_position_risk_query))
        .route("/fapi/v1/openOrders", get(handle_open_orders_query))
        .route("/dapi/v1/openOrders", get(handle_open_orders_query))
        .route(
            "/fapi/v1/order",
            post(handle_order_submit)
                .delete(handle_order_cancel)
                .put(handle_order_modify)
                .get(handle_order_query),
        )
        .route(
            "/dapi/v1/order",
            delete(handle_order_cancel)
                .put(handle_order_modify)
                .get(handle_order_query),
        )
        .route(
            "/fapi/v1/batchOrders",
            post(handle_batch_submit).delete(handle_batch_cancel),
        )
        .route(
            "/dapi/v1/batchOrders",
            post(handle_batch_submit).delete(handle_batch_cancel),
        )
        .route("/fapi/v1/allOpenOrders", delete(handle_cancel_all_orders))
        .route("/dapi/v1/allOpenOrders", delete(handle_cancel_all_orders))
        .route(
            "/fapi/v1/openAlgoOrders",
            get(handle_open_algo_orders_query),
        )
        .route(
            "/dapi/v1/openAlgoOrders",
            get(handle_open_algo_orders_query),
        )
        .route(
            "/fapi/v1/algoOrder",
            get(handle_algo_order_query).delete(handle_algo_order_cancel),
        )
        .route(
            "/fapi/v1/algoOpenOrders",
            delete(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&json!({"code": 200, "msg": "success"}))
            }),
        )
        .route(
            "/dapi/v1/algoOpenOrders",
            delete(|| async { json_response(&json!({"code": 200, "msg": "success"})) }),
        )
        .route("/fapi/v1/allOrders", get(handle_all_orders_query))
        .route("/dapi/v1/allOrders", get(handle_all_orders_query))
        .route("/fapi/v1/allAlgoOrders", get(handle_all_algo_orders_query))
        .route(
            "/fapi/v1/userTrades",
            get(handle_user_trades_query).layer(Extension(trade_time)),
        )
        .route(
            "/dapi/v1/userTrades",
            get(handle_user_trades_query).layer(Extension(trade_time)),
        )
        .route("/ws", get(handle_ws))
        .route("/ws/{listen_key}", get(handle_ws))
        .route("/ws-fapi/v1", get(handle_ws_trading))
        .with_state(state)
}

async fn handle_cooldown(Query(query): Query<HashMap<String, String>>) -> Response {
    let status = query["status"].parse::<u16>().unwrap();
    let mut headers = HeaderMap::new();
    if !query.contains_key("unknown") {
        headers.insert("Retry-After", "2".parse().unwrap());
    }

    (
        StatusCode::from_u16(status).unwrap(),
        headers,
        json!({"code": if status == 429 { -1015 } else { -1003 }, "msg": "test cooldown"})
            .to_string(),
    )
        .into_response()
}

async fn handle_hedge_mode_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    json_response(&json!({"dualSidePosition": state.hedge_mode}))
}

async fn handle_listen_key_create(headers: HeaderMap) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    json_response(&json!({"listenKey": "test_listen_key"}))
}

async fn handle_listen_key_keepalive(headers: HeaderMap) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    json_response(&json!({}))
}

async fn handle_listen_key_close(headers: HeaderMap) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    json_response(&json!({}))
}

async fn handle_account_query(headers: HeaderMap) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    json_response(&load_fixture("account_info_v2.json"))
}

async fn handle_position_risk_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    record_query(&state, "positionRisk", query);
    match state.report_fixture_mode {
        ReportFixtureMode::Completed
        | ReportFixtureMode::CompletedAlgo
        | ReportFixtureMode::CompletedAlgoMissingChild => {
            let mut positions = load_fixture("position_risk.json");
            positions[0]["positionAmt"] = json!("0.001");
            positions[0]["entryPrice"] = json!("50000.00");
            positions[0]["positionSide"] = json!(if state.hedge_mode { "LONG" } else { "BOTH" });
            json_response(&positions)
        }
        ReportFixtureMode::Closing
        | ReportFixtureMode::Empty
        | ReportFixtureMode::FillsOnly
        | ReportFixtureMode::Gtd => json_response(&json!([])),
        ReportFixtureMode::ClosePosition
        | ReportFixtureMode::HedgePositions
        | ReportFixtureMode::HedgePositionsWithFills
        | ReportFixtureMode::HedgePositionsWithPartialFills => {
            json_response(&load_fixture("position_risk_hedge.json"))
        }
        ReportFixtureMode::HedgePositionsEqual => {
            let mut positions = load_fixture("position_risk_hedge.json");
            positions[1]["positionAmt"] = json!("-0.005");
            positions[1]["notional"] = json!("-255.0");
            json_response(&positions)
        }
        ReportFixtureMode::InvalidPositions => {
            let positions = load_fixture("position_risk_hedge.json");
            let mut flat_long = positions[0].clone();
            flat_long["positionAmt"] = json!("0.000");
            let valid_short = positions[1].clone();

            let mut missing_side = positions[0].clone();
            missing_side.as_object_mut().unwrap().remove("positionSide");

            let mut invalid_amount = positions[0].clone();
            invalid_amount["positionAmt"] = json!("invalid-amount");

            let mut invalid_amount_out_of_scope = positions[0].clone();
            invalid_amount_out_of_scope["symbol"] = json!("SOLUSDT");
            invalid_amount_out_of_scope["positionAmt"] = json!("invalid-amount-out-of-scope");

            let mut unresolved_instrument = positions[0].clone();
            unresolved_instrument["symbol"] = json!("ETHUSDT");

            let mut unknown_side = positions[0].clone();
            unknown_side["positionSide"] = json!("UNRECOGNIZED");

            let mut invalid_entry_price = positions[0].clone();
            invalid_entry_price["entryPrice"] = json!("invalid-entry-price");

            let mut contradictory_side = positions[0].clone();
            contradictory_side["positionAmt"] = json!("-0.005");

            json_response(&json!([
                flat_long,
                missing_side,
                invalid_amount,
                invalid_amount_out_of_scope,
                unresolved_instrument,
                unknown_side,
                invalid_entry_price,
                contradictory_side,
                valid_short,
            ]))
        }
        ReportFixtureMode::Delivery => {
            let mut positions = load_fixture("position_risk.json");
            positions[0]["symbol"] = json!("BTCUSDT_260925");
            json_response(&positions)
        }
        ReportFixtureMode::InvalidFill
        | ReportFixtureMode::PaginatedFills
        | ReportFixtureMode::PreBoundaryFill
        | ReportFixtureMode::HistoryFailure
        | ReportFixtureMode::Populated
        | ReportFixtureMode::MismatchedAlgoId
        | ReportFixtureMode::DirectAlgo => json_response(&load_fixture("position_risk.json")),
    }
}

async fn handle_open_orders_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    record_query(&state, "openOrders", query);

    match state.report_fixture_mode {
        ReportFixtureMode::Closing
        | ReportFixtureMode::Completed
        | ReportFixtureMode::CompletedAlgo
        | ReportFixtureMode::CompletedAlgoMissingChild => json_response(&json!([])),
        ReportFixtureMode::ClosePosition
        | ReportFixtureMode::Empty
        | ReportFixtureMode::FillsOnly
        | ReportFixtureMode::HedgePositions
        | ReportFixtureMode::HedgePositionsEqual
        | ReportFixtureMode::HedgePositionsWithFills
        | ReportFixtureMode::HedgePositionsWithPartialFills
        | ReportFixtureMode::InvalidPositions => json_response(&json!([])),
        ReportFixtureMode::Gtd => {
            let mut order = load_fixture("order_response.json");
            order["timeInForce"] = json!("GTD");
            order["goodTillDate"] = json!(1_700_000_601_000_i64);
            json_response(&json!([order]))
        }
        ReportFixtureMode::Delivery => {
            let mut order = load_fixture("order_response.json");
            order["symbol"] = json!("BTCUSDT_260925");
            json_response(&json!([order]))
        }
        ReportFixtureMode::InvalidFill
        | ReportFixtureMode::PaginatedFills
        | ReportFixtureMode::PreBoundaryFill
        | ReportFixtureMode::HistoryFailure
        | ReportFixtureMode::Populated
        | ReportFixtureMode::MismatchedAlgoId
        | ReportFixtureMode::DirectAlgo => {
            json_response(&json!([load_fixture("order_response.json")]))
        }
    }
}

async fn handle_open_algo_orders_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    record_query(&state, "openAlgoOrders", query);

    match state.report_fixture_mode {
        ReportFixtureMode::Closing
        | ReportFixtureMode::Completed
        | ReportFixtureMode::CompletedAlgo
        | ReportFixtureMode::CompletedAlgoMissingChild => json_response(&json!([])),
        ReportFixtureMode::Empty
        | ReportFixtureMode::FillsOnly
        | ReportFixtureMode::HedgePositions
        | ReportFixtureMode::HedgePositionsEqual
        | ReportFixtureMode::HedgePositionsWithFills
        | ReportFixtureMode::HedgePositionsWithPartialFills
        | ReportFixtureMode::InvalidPositions => json_response(&json!([])),
        ReportFixtureMode::ClosePosition => {
            let template = load_fixture("open_algo_orders.json")[0].clone();
            let mut close_long = template.clone();
            close_long["algoId"] = json!(123_456_790);
            close_long["clientAlgoId"] = json!("close-long");
            close_long["side"] = json!("SELL");
            close_long["positionSide"] = json!("LONG");
            close_long["closePosition"] = json!(true);
            close_long["reduceOnly"] = json!(false);
            close_long.as_object_mut().unwrap().remove("quantity");

            let mut close_short = template.clone();
            close_short["algoId"] = json!(123_456_791);
            close_short["clientAlgoId"] = json!("close-short");
            close_short["side"] = json!("BUY");
            close_short["positionSide"] = json!("SHORT");
            close_short["closePosition"] = json!(true);
            close_short["reduceOnly"] = json!(false);
            close_short.as_object_mut().unwrap().remove("quantity");

            let mut ordinary = template.clone();
            ordinary["algoId"] = json!(123_456_792);
            ordinary["clientAlgoId"] = json!("ordinary-zero");
            ordinary["side"] = json!("SELL");
            ordinary["positionSide"] = json!("LONG");
            ordinary["closePosition"] = json!(false);
            ordinary["reduceOnly"] = json!(true);
            ordinary.as_object_mut().unwrap().remove("quantity");

            let mut venue_zero = template.clone();
            venue_zero["algoId"] = json!(123_456_793);
            venue_zero["clientAlgoId"] = json!("close-venue-zero");
            venue_zero["side"] = json!("SELL");
            venue_zero["positionSide"] = json!("LONG");
            venue_zero["closePosition"] = json!(true);
            venue_zero["reduceOnly"] = json!(false);
            venue_zero["quantity"] = json!("0.0000");

            let mut invalid_side = template;
            invalid_side["algoId"] = json!(123_456_794);
            invalid_side["clientAlgoId"] = json!("close-invalid-side");
            invalid_side["side"] = json!("BUY");
            invalid_side["positionSide"] = json!("LONG");
            invalid_side["closePosition"] = json!(true);
            invalid_side["reduceOnly"] = json!(false);
            invalid_side.as_object_mut().unwrap().remove("quantity");

            json_response(&json!([
                close_long,
                close_short,
                ordinary,
                venue_zero,
                invalid_side
            ]))
        }
        ReportFixtureMode::Gtd => {
            let mut orders = load_fixture("open_algo_orders.json");
            orders[0]["timeInForce"] = json!("GTD");
            orders[0]["goodTillDate"] = json!(1_700_000_601_000_i64);
            json_response(&orders)
        }
        ReportFixtureMode::Delivery => {
            let mut orders = load_fixture("open_algo_orders.json");
            orders[0]["symbol"] = json!("BTCUSDT_260925");
            json_response(&orders)
        }
        ReportFixtureMode::InvalidFill
        | ReportFixtureMode::PaginatedFills
        | ReportFixtureMode::PreBoundaryFill
        | ReportFixtureMode::HistoryFailure
        | ReportFixtureMode::Populated
        | ReportFixtureMode::MismatchedAlgoId
        | ReportFixtureMode::DirectAlgo => json_response(&load_fixture("open_algo_orders.json")),
    }
}

async fn handle_algo_order_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }

    record_query(&state, "algoOrder", query.clone());
    if state.responses.algo_order_query {
        let mut order = load_fixture("algo_order_response.json");
        order["algoId"] = json!(22_542_179_i64);
        order["clientAlgoId"] = json!(query.get("clientAlgoId").cloned().unwrap_or_default());
        order["algoStatus"] = json!(
            state
                .responses
                .algo_order_status
                .unwrap_or(state.responses.actual_order_status)
        );
        return json_response(&order);
    }

    let mut orders = match state.report_fixture_mode {
        ReportFixtureMode::Completed => {
            let mut orders = load_fixture("open_algo_orders.json");
            orders[0]["algoId"] = completed_order(&state)["orderId"].clone();
            return json_response(&orders[0]);
        }
        ReportFixtureMode::DirectAlgo => load_fixture("open_algo_orders.json"),
        _ => {
            return command_response(
                CommandResponse::VenueReject {
                    code: -2013,
                    msg: "Order does not exist.",
                },
                &json!({}),
            );
        }
    };

    if query
        .get("clientAlgoId")
        .is_some_and(|id| id.ends_with("dormant-stop"))
    {
        orders[0]["algoId"] = json!(123_456_781);
        orders[0]["clientAlgoId"] = json!("dormant-stop");
        return json_response(&orders[0]);
    }

    if state.responses.algo_order_status == Some("FINISHED") {
        orders[0]["actualOrderId"] = json!("22542179");
        orders[0]["actualQty"] = json!(state.responses.algo_executed_qty);
    }

    if let Some(status) = state.responses.algo_order_status
        && status != "TRIGGERED"
    {
        if state.responses.algo_order_after_regular {
            wait_for_query(state.captured_queries.as_ref().unwrap(), "order").await;
        }

        orders[0]["algoStatus"] = json!(status);
        return command_response(state.responses.algo_order_response, &orders[0]);
    }

    if let Some(quantity) = state.responses.algo_quantity {
        orders[0]["quantity"] = json!(quantity);
        orders[0]["reduceOnly"] = json!(true);
    } else if orders[0]["quantity"] != state.responses.completed_qty {
        orders[0]["closePosition"] = json!(true);
        orders[0]["quantity"] = json!("0");
    }

    orders[0]["actualOrderId"] = json!(22_542_179_i64.to_string());

    if let Some(side) = state.responses.algo_side {
        orders[0]["side"] = json!(side);
    }

    if state.responses.omit_algo_position_side {
        orders[0].as_object_mut().unwrap().remove("positionSide");
    } else {
        orders[0]["positionSide"] = json!(if state.hedge_mode { "SHORT" } else { "BOTH" });
    }

    orders[0]["actualQty"] = json!(state.responses.completed_qty);
    orders[0]["actualPrice"] = json!("50000.00");
    orders[0]["algoStatus"] = json!(state.responses.algo_order_status.unwrap_or("FINISHED"));
    json_response(&orders[0])
}

async fn handle_algo_order_cancel(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    record_query(&state, "algoOrderCancel", query.clone());
    state.request_count.fetch_add(1, Ordering::Relaxed);
    let client_algo_id = query.get("clientAlgoId").cloned().unwrap_or_default();
    command_response(
        state.responses.algo_cancel,
        &json!({
            "algoId": 123_456_789_i64,
            "clientAlgoId": client_algo_id,
            "code": "200",
            "msg": "success",
        }),
    )
}

async fn handle_all_algo_orders_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }

    let requested_algo_id = query
        .get("algoId")
        .and_then(|value| value.parse::<i64>().ok());
    let bulk_history = query.contains_key("startTime");
    record_query(&state, "allAlgoOrders", query);

    if matches!(
        state.report_fixture_mode,
        ReportFixtureMode::CompletedAlgo | ReportFixtureMode::CompletedAlgoMissingChild
    ) {
        let mut orders = load_fixture("open_algo_orders.json");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - 30_000;
        orders[0]["positionSide"] = json!(if state.hedge_mode { "LONG" } else { "BOTH" });
        orders[0]["algoId"] = json!(98765);
        orders[0]["clientAlgoId"] = json!(encode_broker_id(
            &ClientOrderId::from(SEED_CLIENT_ORDER_ID),
            BINANCE_NAUTILUS_FUTURES_BROKER_ID
        ));
        orders[0]["actualOrderId"] = json!("8886774");
        orders[0]["actualQty"] = json!("0.001");
        orders[0]["actualPrice"] = json!("50000.00");
        orders[0]["algoStatus"] = json!("FINISHED");
        orders[0]["createTime"] = json!(now);
        orders[0]["updateTime"] = json!(now);
        if matches!(
            state.report_fixture_mode,
            ReportFixtureMode::CompletedAlgoMissingChild
        ) {
            orders[0]["clientAlgoId"] = json!(encode_broker_id(
                &ClientOrderId::from("purged-child"),
                BINANCE_NAUTILUS_FUTURES_BROKER_ID
            ));
            orders[0]["actualOrderId"] = json!("22542179");
            orders[0]["actualQty"] = json!("0");
            orders[0]["actualPrice"] = json!("0");
            orders[0]["algoStatus"] = json!("CANCELED");
        }

        return json_response(&orders);
    }

    if bulk_history {
        return json_response(&json!([]));
    }

    let Some(requested_algo_id) = requested_algo_id else {
        return json_response(&json!([]));
    };

    match state.report_fixture_mode {
        ReportFixtureMode::Closing
        | ReportFixtureMode::Completed
        | ReportFixtureMode::CompletedAlgo
        | ReportFixtureMode::CompletedAlgoMissingChild => json_response(&json!([])),
        ReportFixtureMode::Delivery
        | ReportFixtureMode::ClosePosition
        | ReportFixtureMode::Empty
        | ReportFixtureMode::FillsOnly
        | ReportFixtureMode::Gtd
        | ReportFixtureMode::HedgePositions
        | ReportFixtureMode::HedgePositionsEqual
        | ReportFixtureMode::HedgePositionsWithFills
        | ReportFixtureMode::HedgePositionsWithPartialFills
        | ReportFixtureMode::InvalidPositions => json_response(&json!([])),
        ReportFixtureMode::InvalidFill
        | ReportFixtureMode::PaginatedFills
        | ReportFixtureMode::PreBoundaryFill
        | ReportFixtureMode::HistoryFailure
        | ReportFixtureMode::Populated
        | ReportFixtureMode::MismatchedAlgoId
        | ReportFixtureMode::DirectAlgo => {
            let mut orders = load_fixture("open_algo_orders.json");
            orders[0]["algoId"] = json!(if matches!(
                state.report_fixture_mode,
                ReportFixtureMode::MismatchedAlgoId
            ) {
                requested_algo_id + 1
            } else {
                requested_algo_id
            });
            orders[0]["actualOrderId"] = json!(22_542_179_i64.to_string());
            orders[0]["actualQty"] = json!("0.001");
            orders[0]["actualPrice"] = json!("50000.00");
            orders[0]["algoStatus"] = json!("FINISHED");
            json_response(&orders)
        }
    }
}

async fn handle_all_orders_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    record_query(&state, "allOrders", query);

    if matches!(state.report_fixture_mode, ReportFixtureMode::HistoryFailure) {
        return command_response(
            CommandResponse::VenueReject {
                code: -1121,
                msg: "Historical source unavailable",
            },
            &json!([]),
        );
    }

    if matches!(
        state.report_fixture_mode,
        ReportFixtureMode::Completed
            | ReportFixtureMode::CompletedAlgo
            | ReportFixtureMode::CompletedAlgoMissingChild
    ) {
        let order = completed_order(&state);
        return json_response(&json!([order]));
    }

    json_response(&json!([]))
}

fn completed_order(state: &CommandResponseState) -> serde_json::Value {
    let mut order = load_fixture("order_response.json");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 30_000;
    order["orderId"] = json!(8_886_774);
    order["clientOrderId"] = json!(encode_broker_id(
        &ClientOrderId::from(SEED_CLIENT_ORDER_ID),
        BINANCE_NAUTILUS_FUTURES_BROKER_ID
    ));

    if matches!(state.report_fixture_mode, ReportFixtureMode::CompletedAlgo) {
        order["clientOrderId"] = json!("venue-trigger-child");
        order["type"] = json!("MARKET");
        order["origType"] = json!("MARKET");
    }

    order["positionSide"] = json!(if state.hedge_mode { "LONG" } else { "BOTH" });
    order["status"] = json!("FILLED");
    order["origQty"] = json!(state.responses.completed_qty);
    order["executedQty"] = json!(state.responses.completed_qty);
    order["avgPrice"] = json!("50000.00");
    order["time"] = json!(now);
    order["updateTime"] = json!(now);
    order
}

async fn handle_user_trades_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Extension(trade_time): Extension<i64>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    let from_id = query
        .get("fromId")
        .and_then(|value| value.parse::<i64>().ok());
    let coinm = query
        .get("symbol")
        .is_some_and(|symbol| symbol.starts_with("BTCUSD_"));
    let child = query.get("orderId").map(String::as_str) == Some("22542179");
    record_query(&state, "userTrades", query);

    match state.report_fixture_mode {
        ReportFixtureMode::Closing
        | ReportFixtureMode::Completed
        | ReportFixtureMode::CompletedAlgo
        | ReportFixtureMode::CompletedAlgoMissingChild => {
            let mut trade = load_fixture("user_trade.json");
            trade["positionSide"] = json!(if state.hedge_mode { "LONG" } else { "BOTH" });
            trade["price"] = json!("50000.00");
            trade["quoteQty"] = json!("50.00");
            trade["time"] = json!(trade_time);

            if matches!(state.report_fixture_mode, ReportFixtureMode::Closing) {
                if coinm {
                    trade["symbol"] = json!("BTCUSD_260925");
                    trade["qty"] = json!("1");
                    trade["commission"] = json!("0.000001");
                    trade["commissionAsset"] = json!("BTC");
                }

                let mut close = trade.clone();
                close["id"] = json!(12_345_679);
                close["orderId"] = json!(8_886_775);
                close["side"] = json!("SELL");
                close["buyer"] = json!(false);
                close["commission"] = json!(if coinm { "0.000002" } else { "0.02" });
                return json_response(&json!([trade, close]));
            }

            json_response(&json!([trade]))
        }
        ReportFixtureMode::ClosePosition
        | ReportFixtureMode::Delivery
        | ReportFixtureMode::Empty
        | ReportFixtureMode::Gtd
        | ReportFixtureMode::HedgePositions
        | ReportFixtureMode::HedgePositionsEqual
        | ReportFixtureMode::InvalidPositions => json_response(&json!([])),
        ReportFixtureMode::HedgePositionsWithFills
        | ReportFixtureMode::HedgePositionsWithPartialFills => {
            let partial = matches!(
                state.report_fixture_mode,
                ReportFixtureMode::HedgePositionsWithPartialFills
            );
            let mut long = load_fixture("user_trade.json");
            long["symbol"] = json!(if coinm { "BTCUSD_260925" } else { "BTCUSDT" });
            long["price"] = json!("50000.0");
            long["qty"] = json!(if partial { "0.001" } else { "0.005" });
            long["quoteQty"] = json!(if partial { "50.0" } else { "250.0" });
            long["realizedPnl"] = json!("0.0");
            long["time"] = json!(trade_time);

            let mut short = long.clone();
            short["id"] = json!(12_345_679);
            short["orderId"] = json!(8_886_775);
            short["price"] = json!("52000.0");
            short["qty"] = json!(if partial { "0.001" } else { "0.002" });
            short["quoteQty"] = json!(if partial { "52.0" } else { "104.0" });
            short["side"] = json!("SELL");
            short["positionSide"] = json!("SHORT");
            short["buyer"] = json!(false);

            json_response(&json!([long, short]))
        }
        ReportFixtureMode::FillsOnly
        | ReportFixtureMode::HistoryFailure
        | ReportFixtureMode::Populated
        | ReportFixtureMode::MismatchedAlgoId
        | ReportFixtureMode::DirectAlgo => {
            let mut trade = load_fixture("user_trade.json");
            if child || matches!(state.report_fixture_mode, ReportFixtureMode::DirectAlgo) {
                trade["orderId"] = json!(22_542_179);
                trade["qty"] = json!(
                    state
                        .responses
                        .trade_qty
                        .unwrap_or(state.responses.completed_qty)
                );
                trade["positionSide"] = json!(if state.hedge_mode { "SHORT" } else { "BOTH" });
                trade["price"] = json!("50000.00");
            }

            trade["time"] = json!(trade_time);
            json_response(&json!([trade]))
        }
        ReportFixtureMode::InvalidFill => {
            let mut trade = load_fixture("user_trade.json");
            trade["time"] = json!(trade_time);
            trade["commission"] = json!("invalid");
            json_response(&json!([trade]))
        }
        ReportFixtureMode::PreBoundaryFill => {
            let mut trade = load_fixture("user_trade.json");
            trade["time"] = json!(
                trade_time - (USER_TRADES_COMPLETE_LOOKBACK_MINS as i64 + 24 * 60) * 60 * 1_000
            );
            json_response(&json!([trade]))
        }
        ReportFixtureMode::PaginatedFills => {
            let mut trade = load_fixture("user_trade.json");
            trade["time"] = json!(trade_time);

            if from_id.is_none() || from_id == Some(0) {
                let trades: Vec<_> = (1..=1000)
                    .map(|id| {
                        trade["id"] = json!(id);
                        trade.clone()
                    })
                    .collect();
                json_response(&json!(trades))
            } else if from_id == Some(1001) {
                let mut duplicate = trade.clone();
                duplicate["id"] = json!(1000);
                trade["id"] = json!(1001);
                json_response(&json!([duplicate, trade]))
            } else {
                json_response(&json!([]))
            }
        }
    }
}

async fn handle_order_submit(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    state.request_count.fetch_add(1, Ordering::Relaxed);
    command_response(state.responses.submit, &load_fixture("order_response.json"))
}

async fn handle_order_cancel(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    record_query(&state, "orderCancel", query);
    state.request_count.fetch_add(1, Ordering::Relaxed);
    let mut response = load_fixture("order_response.json");
    response["status"] = json!("CANCELED");
    command_response(state.responses.cancel, &response)
}

async fn handle_order_modify(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }

    let response = amended_order_response(&json!(&query));
    record_query(&state, "orderModify", query);
    state.request_count.fetch_add(1, Ordering::Relaxed);
    command_response(state.responses.modify, &response)
}

fn amended_order_response(params: &serde_json::Value) -> serde_json::Value {
    let mut response = load_fixture("order_response.json");
    response["origQty"] = params["quantity"].clone();
    response["price"] = params["price"].clone();
    response["reduceOnly"] = json!(params["reduceOnly"] == "true");
    response
}

async fn handle_order_query(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }

    let is_actual_order = query.get("orderId").map(String::as_str) == Some("22542179")
        || (state.responses.actual_order_client_id == Some("test-algo-order-1")
            && query
                .get("origClientOrderId")
                .is_some_and(|id| id.ends_with("test-algo-order-1")));
    let coinm = query
        .get("symbol")
        .is_some_and(|symbol| symbol.starts_with("BTCUSD_"));
    record_query(&state, "order", query);
    state.request_count.fetch_add(1, Ordering::Relaxed);

    if matches!(state.report_fixture_mode, ReportFixtureMode::Completed) {
        return json_response(&completed_order(&state));
    }

    if matches!(state.report_fixture_mode, ReportFixtureMode::Closing) {
        let mut order = load_fixture("order_response.json");
        if coinm {
            order["symbol"] = json!("BTCUSD_260925");
            order["origQty"] = json!("1");
        }

        order["orderId"] = json!(8_886_775);
        order["clientOrderId"] = json!(encode_broker_id(
            &ClientOrderId::from("close-order"),
            BINANCE_NAUTILUS_FUTURES_BROKER_ID,
        ));
        order["side"] = json!("SELL");
        order["positionSide"] = json!("BOTH");
        order["reduceOnly"] = json!(true);
        order["status"] = json!(state.responses.actual_order_status);

        order["executedQty"] = json!(state.responses.completed_qty);

        return command_response(state.responses.actual_order_query, &order);
    }

    if is_actual_order {
        let mut order = load_fixture("order_response.json");
        order["orderId"] = json!(22_542_179_i64);
        order["positionSide"] = json!(if state.hedge_mode { "SHORT" } else { "BOTH" });
        order["status"] = json!(state.responses.actual_order_status);
        order["reduceOnly"] = json!(state.responses.actual_order_reduce_only);

        if let Some(client_order_id) = state.responses.actual_order_client_id {
            order["clientOrderId"] = json!(client_order_id);
        }

        if coinm {
            order["symbol"] = json!("BTCUSD_260925");
            order["origQty"] = json!("1");
        } else {
            order["origQty"] = json!(
                state
                    .responses
                    .actual_order_orig_qty
                    .unwrap_or(state.responses.completed_qty)
            );
        }

        order["executedQty"] = json!(match (state.responses.actual_order_status, coinm) {
            ("FILLED", true) => "1",
            ("FILLED", false) => state.responses.completed_qty,
            ("CANCELED" | "EXPIRED" | "PARTIALLY_FILLED", false)
                if state.responses.actual_order_orig_qty.is_some() =>
                state.responses.completed_qty,
            _ => "0",
        });
        order["avgPrice"] = json!(if state.responses.invalid_actual_order {
            "invalid"
        } else {
            "50000.00"
        });
        return command_response(state.responses.actual_order_query, &order);
    }
    command_response(state.responses.submit, &load_fixture("order_response.json"))
}

async fn handle_batch_cancel(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    let count = batch_cancel_item_count(&query).max(1);
    record_query(&state, "batchOrders", query);
    state.request_count.fetch_add(1, Ordering::Relaxed);
    if let CommandResponse::BatchPerOrderReject { code, msg } = state.responses.batch_cancel {
        let errors = (0..count)
            .map(|_| json!({"code": code, "msg": msg}))
            .collect::<Vec<_>>();
        return json_response(&json!(errors));
    }

    command_response(state.responses.batch_cancel, &json!([]))
}

async fn handle_cancel_all_orders(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    state.request_count.fetch_add(1, Ordering::Relaxed);
    command_response(
        state.responses.cancel_all,
        &json!({"code": 200, "msg": "The operation of cancel all open order is done."}),
    )
}

async fn handle_batch_submit(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response();
    }
    let count = batch_order_item_count(&query).max(1);
    record_query(&state, "batchOrders", query);
    state.request_count.fetch_add(1, Ordering::Relaxed);

    let responses = (0..count)
        .map(|index| {
            let mut response = load_fixture("order_response.json");
            response["orderId"] = json!(22_542_179 + index as i64);
            response
        })
        .collect::<Vec<_>>();
    command_response(state.responses.submit, &json!(responses))
}

fn batch_cancel_item_count(query: &HashMap<String, String>) -> usize {
    ["orderIdList", "origClientOrderIdList"]
        .into_iter()
        .filter_map(|key| query.get(key))
        .filter_map(|value| serde_json::from_str::<Vec<serde_json::Value>>(value).ok())
        .map(|values| values.len())
        .sum()
}

fn batch_order_item_count(query: &HashMap<String, String>) -> usize {
    query
        .get("batchOrders")
        .and_then(|value| serde_json::from_str::<Vec<serde_json::Value>>(value).ok())
        .map_or(0, |values| values.len())
}

fn command_response(response: CommandResponse, success: &serde_json::Value) -> Response {
    match response {
        CommandResponse::Success => json_response(success),
        CommandResponse::Throttled { status } => (
            StatusCode::from_u16(status).unwrap(),
            [("Retry-After", "1")],
            json!({"code": -1003, "msg": "test throttle"}).to_string(),
        )
            .into_response(),
        CommandResponse::AmbiguousFailure => (
            StatusCode::SERVICE_UNAVAILABLE,
            [("content-type", "text/plain")],
            "temporary gateway failure",
        )
            .into_response(),
        CommandResponse::TransportFailure => Response::new(axum::body::Body::from_stream(
            futures_util::stream::once(async {
                Err::<axum::body::Bytes, _>(std::io::Error::other("injected connection EOF"))
            }),
        )),
        CommandResponse::DelayedSuccess => command_response(
            CommandResponse::SuccessAfter(Duration::from_secs(3)),
            success,
        ),
        CommandResponse::SuccessAfter(delay) => {
            let body = serde_json::to_vec(success).unwrap();
            (
                [("content-type", "application/json")],
                axum::body::Body::from_stream(futures_util::stream::once(async move {
                    tokio::time::sleep(delay).await;
                    Ok::<_, std::io::Error>(axum::body::Bytes::from(body))
                })),
            )
                .into_response()
        }
        CommandResponse::BatchPerOrderReject { code, msg } => {
            json_response(&json!([{"code": code, "msg": msg}]))
        }
        CommandResponse::VenueReject { code, msg } => (
            StatusCode::BAD_REQUEST,
            [("content-type", "application/json")],
            json!({"code": code, "msg": msg}).to_string(),
        )
            .into_response(),
    }
}

fn create_exec_test_router_with_algo_capture_and_hedge_mode(
    captured_query: &Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
    hedge_mode: bool,
) -> Router {
    create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode,
    })
    .route(
        "/fapi/v1/algoOrder",
        post({
            let captured_query = captured_query.clone();

            move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }

                *captured_query.lock() = Some(query);

                json_response(&json!({
                    "algoId": 12345,
                    "clientAlgoId": "test-algo-order-001",
                    "algoType": "CONDITIONAL",
                    "orderType": "TRAILING_STOP_MARKET",
                    "symbol": "BTCUSDT",
                    "side": "SELL",
                    "positionSide": "BOTH",
                    "timeInForce": "GTC",
                    "quantity": "0.001",
                    "algoStatus": "NEW",
                    "triggerPrice": "10000.00",
                    "price": "0",
                    "workingType": "MARK_PRICE",
                    "activatePrice": "10000.00",
                    "callbackRate": "0.25",
                    "reduceOnly": true,
                    "closePosition": false,
                    "priceProtect": false,
                    "selfTradePreventionMode": "NONE"
                }))
            }
        }),
    )
}

async fn start_exec_test_server() -> SocketAddr {
    let router = create_exec_test_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    addr
}

async fn start_exec_test_server_with_settings_reject(
    leverage_message: &'static str,
) -> (SocketAddr, Arc<Mutex<Vec<Uri>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();

    let reject = |code, msg| {
        post(move |headers: HeaderMap| async move {
            if !has_auth_headers(&headers) {
                return unauthorized_response();
            }

            command_response(
                CommandResponse::VenueReject { code, msg },
                &serde_json::Value::Null,
            )
        })
    };

    let leverage = reject(-4028, leverage_message);
    let margin_type = reject(-4046, "No need to change margin type");

    let router = create_exec_test_router()
        .route("/fapi/v1/leverage", leverage.clone())
        .route("/dapi/v1/leverage", leverage)
        .route("/fapi/v1/marginType", margin_type.clone())
        .route("/dapi/v1/marginType", margin_type)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            captured.lock().push(request.uri().clone());
            next.run(request)
        }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    (addr, requests)
}

async fn start_exec_test_server_with_command_responses(
    responses: CommandResponses,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let request_count = Arc::new(AtomicUsize::new(0));
    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses,
        request_count: request_count.clone(),
        captured_queries: None,
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, request_count)
}

async fn start_exec_test_server_with_batch_submit_gate(
    code: i64,
    status: &'static str,
    query_response: CommandResponse,
) -> (SocketAddr, Arc<AtomicUsize>, Arc<tokio::sync::Notify>) {
    let request_count = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = request_count.clone();
    let gate = release.clone();

    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses {
            cancel_all: CommandResponse::AmbiguousFailure,
            ..Default::default()
        },
        request_count: request_count.clone(),
        captured_queries: None,
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    })
    .layer(middleware::from_fn(move |request: Request, next: Next| {
        let requests = requests.clone();
        let gate = gate.clone();
        async move {
            let path = request.uri().path();

            if matches!(path, "/fapi/v1/batchOrders" | "/dapi/v1/batchOrders")
                && request.method() == Method::POST
            {
                let Query(query) =
                    Query::<HashMap<String, String>>::try_from_uri(request.uri()).unwrap();
                let count = batch_order_item_count(&query);
                requests.fetch_add(1, Ordering::Relaxed);
                gate.notified().await;
                let errors: Vec<_> = (0..count)
                    .map(|_| json!({"code": code, "msg": "mock submit error"}))
                    .collect();
                return json_response(&json!(errors));
            }

            if matches!(path, "/fapi/v1/order" | "/dapi/v1/order")
                && request.method() == Method::GET
            {
                let Query(query) =
                    Query::<HashMap<String, String>>::try_from_uri(request.uri()).unwrap();
                requests.fetch_add(1, Ordering::Relaxed);
                let client_id = &query["origClientOrderId"];
                let mut response = load_fixture("order_response.json");
                response["clientOrderId"] = json!(client_id);
                response["orderId"] = json!(22_542_179_i64 + i64::from(client_id.ends_with("002")));
                response["status"] = json!(status);
                response["symbol"] = json!(query["symbol"]);
                response["executedQty"] = json!("0");
                if query["symbol"].starts_with("BTCUSD_") {
                    response["origQty"] = json!("1");
                }

                return command_response(query_response, &response);
            }

            next.run(request).await
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    (addr, request_count, release)
}

async fn start_exec_test_server_with_query_capture() -> (SocketAddr, CapturedQueries) {
    start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Empty,
    )
    .await
}

async fn start_exec_test_server_with_query_capture_and_responses(
    responses: CommandResponses,
    report_fixture_mode: ReportFixtureMode,
) -> (SocketAddr, CapturedQueries) {
    start_exec_test_server_with_query_capture_and_responses_and_hedge_mode(
        responses,
        report_fixture_mode,
        false,
    )
    .await
}

async fn start_exec_test_server_with_query_capture_and_responses_and_hedge_mode(
    responses: CommandResponses,
    report_fixture_mode: ReportFixtureMode,
    hedge_mode: bool,
) -> (SocketAddr, CapturedQueries) {
    let captured_queries = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses,
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: Some(captured_queries.clone()),
        captured_ws_trading_messages: None,
        report_fixture_mode,
        hedge_mode,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, captured_queries)
}

async fn start_exec_test_server_with_ws_trading_capture() -> (SocketAddr, CapturedWsTradingMessages)
{
    start_exec_test_server_with_ws_trading_capture_and_hedge_mode(
        false,
        CommandResponses::default(),
    )
    .await
}

async fn start_exec_test_server_with_ws_trading_capture_and_hedge_mode(
    hedge_mode: bool,
    responses: CommandResponses,
) -> (SocketAddr, CapturedWsTradingMessages) {
    let captured_ws_trading_messages = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses,
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: Some(captured_ws_trading_messages.clone()),
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, captured_ws_trading_messages)
}

async fn start_exec_test_server_with_algo_capture() -> (
    SocketAddr,
    Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
) {
    start_exec_test_server_with_algo_capture_and_hedge_mode(false).await
}

async fn start_exec_test_server_with_algo_capture_and_hedge_mode(
    hedge_mode: bool,
) -> (
    SocketAddr,
    Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
) {
    let captured_query = Arc::new(parking_lot::Mutex::new(None));
    let router =
        create_exec_test_router_with_algo_capture_and_hedge_mode(&captured_query, hedge_mode);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, captured_query)
}

async fn start_exec_test_server_with_gtd_algo_and_ws_capture() -> (
    SocketAddr,
    Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
    CapturedWsTradingMessages,
) {
    let captured_query = Arc::new(parking_lot::Mutex::new(None));
    let captured_ws_trading_messages = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: Some(captured_ws_trading_messages.clone()),
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    })
    .route(
        "/fapi/v1/algoOrder",
        post({
            let captured_query = captured_query.clone();

            move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }

                *captured_query.lock() = Some(query.clone());
                json_response(&json!({
                    "algoId": 12345,
                    "clientAlgoId": query.get("clientAlgoId").cloned().unwrap_or_default(),
                    "algoType": "CONDITIONAL",
                    "orderType": "STOP",
                    "symbol": "BTCUSDT",
                    "side": "SELL",
                    "positionSide": "BOTH",
                    "timeInForce": "GTD",
                    "quantity": "0.001",
                    "algoStatus": "NEW",
                    "triggerPrice": "55000.00",
                    "price": "56000.00",
                    "workingType": "MARK_PRICE",
                    "goodTillDate": query.get("goodTillDate").and_then(|value| value.parse::<i64>().ok()).unwrap_or_default()
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, captured_query, captured_ws_trading_messages)
}

fn create_exec_test_router_with_order_capture(
    captured_query: &Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
    hedge_mode: bool,
) -> Router {
    let captured = captured_query.clone();

    // Build a fresh router but override the /fapi/v1/order POST to capture query params
    Router::new()
        .route("/fapi/v1/ping", get(|| async { json_response(&json!({})) }))
        .route(
            "/fapi/v1/exchangeInfo",
            get(|| async { json_response(&exchange_info_response()) }),
        )
        .route(
            "/fapi/v1/positionSide/dual",
            get(move |headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&json!({"dualSidePosition": hedge_mode}))
            }),
        )
        .route(
            "/fapi/v1/listenKey",
            post(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&json!({"listenKey": "test_listen_key"}))
            })
            .put(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&json!({}))
            })
            .delete(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&json!({}))
            }),
        )
        .route(
            "/fapi/v2/account",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&load_fixture("account_info_v2.json"))
            }),
        )
        .route(
            "/fapi/v2/positionRisk",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&load_fixture("position_risk.json"))
            }),
        )
        .route(
            "/fapi/v1/openOrders",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }
                json_response(&json!([]))
            }),
        )
        .route(
            "/fapi/v1/order",
            post({
                move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
                    let captured = captured.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response();
                        }
                        let mut response = load_fixture("order_response.json");
                        if let Some(symbol) = query.get("symbol") {
                            response["symbol"] = json!(symbol);
                        }
                        *captured.lock() = Some(query);
                        json_response(&response)
                    }
                }
            }),
        )
        .route("/ws", get(handle_ws))
}

async fn start_exec_test_server_with_order_capture() -> (
    SocketAddr,
    Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
) {
    start_exec_test_server_with_order_capture_and_hedge_mode(false).await
}

async fn start_exec_test_server_with_order_capture_and_hedge_mode(
    hedge_mode: bool,
) -> (
    SocketAddr,
    Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
) {
    let captured_query = Arc::new(parking_lot::Mutex::new(None));
    let router = create_exec_test_router_with_order_capture(&captured_query, hedge_mode);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, captured_query)
}

fn create_test_execution_client(
    base_url_http: String,
    base_url_ws: String,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_leverages(base_url_http, base_url_ws, None)
}

fn create_test_execution_client_for_product(
    base_url_http: String,
    base_url_ws: String,
    product_type: BinanceProductType,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_config(
        base_url_http,
        base_url_ws,
        product_type,
        None,
        BinanceInstrumentProviderConfig::default(),
        true,
    )
}

fn create_test_execution_client_with_leverages(
    base_url_http: String,
    base_url_ws: String,
    futures_leverages: Option<HashMap<String, u32>>,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_config(
        base_url_http,
        base_url_ws,
        BinanceProductType::UsdM,
        futures_leverages,
        BinanceInstrumentProviderConfig::default(),
        true,
    )
}

fn create_test_execution_client_with_provider(
    base_url_http: String,
    base_url_ws: String,
    instrument_provider: BinanceInstrumentProviderConfig,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_config(
        base_url_http,
        base_url_ws,
        BinanceProductType::UsdM,
        None,
        instrument_provider,
        true,
    )
}

fn create_test_execution_client_with_config(
    base_url_http: String,
    base_url_ws: String,
    product_type: BinanceProductType,
    futures_leverages: Option<HashMap<String, u32>>,
    instrument_provider: BinanceInstrumentProviderConfig,
    use_position_ids: bool,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BINANCE-001");
    let client_id = *BINANCE_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BINANCE_VENUE,
        OmsType::Hedging,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = BinanceExecutionClientConfig {
        account_id,
        product_type,
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        use_ws_trading: false,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        futures_leverages,
        instrument_provider,
        use_position_ids,
        ..Default::default()
    };

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = BinanceFuturesExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

fn create_test_execution_client_from_config(
    config: &BinanceExecutionClientConfig,
    cache: Rc<RefCell<Cache>>,
    use_factory: bool,
) -> anyhow::Result<Box<dyn ExecutionClient>> {
    let trader_id = test_trader_id();

    if use_factory {
        return BinanceExecutionClientFactory::new().create(
            trader_id,
            "BINANCE",
            config,
            cache.into(),
            Rc::new(RefCell::new(VirtualClock::new())),
        );
    }

    let core = ExecutionClientCore::new(
        trader_id,
        *BINANCE_CLIENT_ID,
        *BINANCE_VENUE,
        OmsType::Netting,
        config.account_id,
        AccountType::Margin,
        None,
        cache,
    );

    let client = BinanceFuturesExecutionClient::new(core, config.clone())?;
    Ok(Box::new(client))
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("100.0 USDT"),
            Money::from("0 USDT"),
            Money::from("100.0 USDT"),
        )],
        vec![],
        true,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Margin(MarginAccount::new(account_state, true));
    cache.borrow_mut().add_account(account).unwrap();
}

fn add_test_instrument_to_cache(cache: &Rc<RefCell<Cache>>) {
    let exchange_info: BinanceFuturesUsdExchangeInfo =
        serde_json::from_value(exchange_info_response()).unwrap();
    let symbol = exchange_info.symbols.first().unwrap();
    let instrument =
        parse_usdm_instrument(symbol, UnixNanos::default(), UnixNanos::default()).unwrap();

    cache.borrow_mut().add_instrument(instrument).unwrap();
}

fn add_recovery_stop_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    initial_id: Option<VenueOrderId>,
    short_qty: Option<Quantity>,
) {
    let close_position = short_qty.is_some();
    let order =
        add_stop_market_order_to_cache(cache, client_order_id, OrderSide::Buy, close_position);
    let account_id = AccountId::from("BINANCE-001");
    let event = match initial_id {
        Some(id) => TestOrderEventStubs::accepted(&order, account_id, id),
        None => TestOrderEventStubs::submitted(&order, account_id),
    };

    cache.borrow_mut().update_order(&event).unwrap();

    let Some(quantity) = short_qty else {
        return;
    };

    let instrument_id = test_instrument_id();
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let strategy_id = test_strategy_id();
    let opening_fill = OrderFilledSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("open-short"))
        .venue_order_id(VenueOrderId::from("8886774"))
        .account_id(AccountId::from("BINANCE-001"))
        .trade_id(TradeId::from("12345677"))
        .order_side(OrderSide::Sell)
        .last_qty(quantity)
        .last_px(Price::from("51000.00"))
        .currency(Currency::USDT())
        .position_id(PositionId::new(format!("{instrument_id}-{strategy_id}")))
        .build();
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
}

fn add_legacy_hedge_position_to_cache(cache: &Rc<RefCell<Cache>>) {
    let instrument_id = test_instrument_id();
    let account_id = AccountId::from("BINANCE-001");
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let opening_fill = OrderFilledSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-LEGACY-LONG"))
        .venue_order_id(VenueOrderId::from("V-LEGACY-LONG"))
        .account_id(account_id)
        .trade_id(TradeId::from("T-LEGACY-LONG"))
        .order_side(OrderSide::Buy)
        .last_qty(Quantity::from("0.005"))
        .last_px(Price::from("50000.0"))
        .currency(Currency::USDT())
        .position_id(PositionId::from("P-LEGACY-LONG"))
        .build();
    let position = Position::new(&instrument, opening_fill);

    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
}

#[rstest]
#[tokio::test]
async fn test_client_creation() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (client, _rx, _cache) = create_test_execution_client(base_url_http, base_url_ws);

    assert_eq!(client.client_id(), *BINANCE_CLIENT_ID);
    assert_eq!(client.venue(), *BINANCE_VENUE);
    assert_eq!(client.oms_type(), OmsType::Hedging);
    assert!(!client.is_connected());
}

#[rstest]
fn test_client_creation_rejects_spot_product_type() {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BINANCE-001");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let core = ExecutionClientCore::new(
        trader_id,
        *BINANCE_CLIENT_ID,
        *BINANCE_VENUE,
        OmsType::Hedging,
        account_id,
        AccountType::Margin,
        None,
        cache,
    );
    let config = BinanceExecutionClientConfig {
        account_id,
        product_type: BinanceProductType::Spot,
        ..Default::default()
    };

    let result = BinanceFuturesExecutionClient::new(core, config);

    let Err(e) = result else {
        panic!("futures execution client should reject Spot product type");
    };
    assert_eq!(
        e.to_string(),
        "BinanceFuturesExecutionClient requires UsdM or CoinM product type, was Spot",
    );
}

#[rstest]
fn test_client_creation_rejects_coinm_trade_lite(#[values(false, true)] use_factory: bool) {
    let config = BinanceExecutionClientConfig::builder()
        .product_type(BinanceProductType::CoinM)
        .environment(BinanceEnvironment::Testnet)
        .use_trade_lite(true)
        .build();
    let cache = Rc::new(RefCell::new(Cache::default()));

    let result = create_test_execution_client_from_config(&config, cache, use_factory);

    let Err(e) = result else {
        panic!("COIN-M execution client should reject use_trade_lite");
    };

    assert_eq!(
        e.to_string(),
        "use_trade_lite is not supported for COIN-M Futures clients"
    );
}

#[rstest]
#[tokio::test]
async fn test_unknown_ban_rejects_submit_without_transmission() {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx, cache) =
        create_test_execution_client(url.clone(), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let throttle = BinanceRawFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(url.clone()),
        None,
        None,
        None,
    )
    .unwrap();

    let blocked = throttle
        .post::<_, serde_json::Value>(
            "cooldown",
            Some(&HashMap::from([("status", 418), ("unknown", 1)])),
            None,
            true,
            true,
        )
        .await;
    let client_order_id = ClientOrderId::from("unknown-ban-submit-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    client.submit_order(submit_order_command(&order)).unwrap();
    let event = recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.client_order_id == client_order_id
    )).await;
    let shutdown_error = client.disconnect().await.unwrap_err();

    assert_eq!(
        shutdown_error.to_string(),
        "Binance Futures shutdown failed: failed to close listen key"
    );
    assert!(blocked.is_err());
    assert_eq!(request_count.load(Ordering::Relaxed), 0);

    let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = event else {
        panic!("expected rejection")
    };

    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.instrument_id, order.instrument_id());
    assert_eq!(event.strategy_id, order.strategy_id());
    assert_eq!(
        event.reason,
        "submit-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
    );
}

#[rstest]
#[case::cancel(false)]
#[case::modify(true)]
#[tokio::test]
async fn test_cooldown_denies_pending_command_without_closing_order(#[case] modify: bool) {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx, cache) =
        create_test_execution_client(url.clone(), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let throttle = BinanceRawFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(url.clone()),
        None,
        None,
        None,
    )
    .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut manager = ExecutionManager::new(
        clock,
        cache.clone(),
        ExecutionManagerConfig {
            inflight_threshold_ms: 500,
            inflight_max_retries: 1,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(manager.check_open_orders(&[&client]).await.is_empty());
    let blocked = throttle
        .post::<_, serde_json::Value>(
            "cooldown",
            Some(&HashMap::from([("status", 418)])),
            None,
            true,
            true,
        )
        .await;
    let expires = tokio::time::Instant::now() + Duration::from_millis(2100);
    let client_order_id = ClientOrderId::from("cooldown-pending-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    let account_id = AccountId::from("BINANCE-001");
    let venue_order_id = VenueOrderId::from("12345");
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();

    let command_id = nautilus_core::UUID4::new();

    let pending = if modify {
        let mut event = OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .venue_order_id(venue_order_id)
            .build();
        event.causation_id = Some(command_id);
        OrderEventAny::PendingUpdate(event)
    } else {
        let mut event = OrderPendingCancelSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .venue_order_id(venue_order_id)
            .build();
        event.causation_id = Some(command_id);
        OrderEventAny::PendingCancel(event)
    };

    cache.borrow_mut().update_order(&pending).unwrap();
    manager.register_inflight(client_order_id, command_id);
    if modify {
        let mut command = modify_order_command(client_order_id);
        command.command_id = command_id;
        client.modify_order(command).unwrap();
    } else {
        let mut command = cancel_order_command(client_order_id);
        command.command_id = command_id;
        client.cancel_order(command).unwrap();
    }

    let denied = tokio::time::timeout(Duration::from_millis(250), recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) if event.client_order_id == client_order_id
    ) || matches!(event,
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) if event.client_order_id == client_order_id
    ))).await.unwrap();

    let ExecutionEvent::Order(denied) = denied else {
        panic!("expected command denial")
    };

    cache.borrow_mut().update_order(&denied).unwrap();
    manager.observe_order_event(&denied);
    let before_expiry = request_count.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let exhausted = manager.check_inflight_orders();
    tokio::time::sleep_until(expires).await;
    let before_disconnect = request_count.load(Ordering::Relaxed);
    let shutdown_error = client.disconnect().await.err().map(|e| e.to_string());
    let cached = cache.borrow().order_owned(&client_order_id).unwrap();

    assert!(blocked.is_err());
    assert!(!client.retain_unresolved_submissions());
    assert_eq!(before_expiry, 0);
    assert_eq!(before_disconnect, 0);
    assert_eq!(request_count.load(Ordering::Relaxed), usize::from(!modify));
    assert_eq!(
        shutdown_error,
        (!modify).then(|| format!(
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"{client_order_id}\"]; venue orders may remain open"
        ))
    );
    assert!(exhausted.events.is_empty());
    assert!(exhausted.queries.is_empty());
    assert_eq!(cached.status(), OrderStatus::Accepted);
    assert_eq!(cached.venue_order_id(), Some(venue_order_id));
    assert_eq!(cached.price(), Some(Price::from("50000.00")));
    assert_eq!(cached.quantity(), Quantity::from("0.001"));

    match denied {
        OrderEventAny::ModifyDenied(event) if modify => {
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(
                event.reason,
                "modify-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
            );
        }
        OrderEventAny::CancelDenied(event) if !modify => {
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(
                event.reason,
                "cancel-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
            );
        }
        event => panic!("unexpected denial: {event:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_algo_cancel_keeps_throttle_outcome_when_fallback_blocked(
    #[values(429_u16, 418)] status: u16,
) {
    let (addr, request_count) = start_exec_test_server_with_command_responses(CommandResponses {
        algo_cancel: CommandResponse::Throttled { status },
        ..Default::default()
    })
    .await;

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::from("throttled-algo-001");
    let order = add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Buy, false);
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from("12345"),
        ))
        .unwrap();
    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();
    wait_for_command_requests(&request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let shutdown_error = client.disconnect().await.unwrap_err();

    assert_eq!(
        shutdown_error.to_string(),
        "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"throttled-algo-001\"]; venue orders may remain open"
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 2);
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
}

#[rstest]
#[tokio::test]
async fn test_algo_cancel_keeps_venue_error_when_fallback_not_sent(
    #[values(-2011_i64, -2013)] code: i64,
    #[values(false, true)] block_fallback: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let throttle = BinanceRawFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        None,
        None,
        Some(url.clone()),
        None,
        None,
        None,
    )
    .unwrap();
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    })
    .layer(middleware::from_fn(move |request: Request, next: Next| {
        let captured = captured.clone();
        let throttle = throttle.clone();
        async move {
            let path = request.uri().path();

            if matches!(path, "/fapi/v1/order" | "/fapi/v1/algoOrder") {
                captured
                    .lock()
                    .push((request.method().clone(), path.to_string()));
            }

            if path == "/fapi/v1/algoOrder" && request.method() == Method::GET {
                return json_response(&load_fixture("algo_order_response.json"));
            }

            if path == "/fapi/v1/algoOrder" && request.method() == Method::DELETE {
                if block_fallback {
                    let error = throttle
                        .post::<(), serde_json::Value>("throttle", None, None, false, false)
                        .await
                        .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        "Binance error -1003 (HTTP 429): test throttle"
                    );
                }

                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"code":code,"msg":"algo missing"})),
                )
                    .into_response();
            }

            if path == "/fapi/v1/order" && request.method() == Method::GET {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"code": -2013, "msg": "regular lookup missing"})),
                )
                    .into_response();
            }

            next.run(request).await
        }
    }))
    .route(
        "/fapi/v1/throttle",
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", "2")],
                axum::Json(json!({"code":-1003,"msg":"test throttle"})),
            )
        }),
    );

    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (mut client, mut rx, cache) = create_test_execution_client(url, format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::from("O-20260922-160119-V2-000-8");
    let order = add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Buy, false);
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from("12345"),
        ))
        .unwrap();
    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) if event.client_order_id == client_order_id
        )
    })
    .await;

    tokio::time::sleep(Duration::from_millis(2100)).await;
    let requests_before_shutdown = requests.lock().clone();
    let shutdown_error = client.disconnect().await.unwrap_err();
    server.abort();

    let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) = event else {
        panic!("Expected cancel rejection")
    };

    assert_eq!(
        event.reason.as_str(),
        format!("cancel-order-error: Binance error {code} (HTTP 400): algo missing")
    );
    let mut expected_requests = vec![
        (Method::GET, "/fapi/v1/algoOrder".to_string()),
        (Method::GET, "/fapi/v1/algoOrder".to_string()),
        (Method::DELETE, "/fapi/v1/algoOrder".to_string()),
    ];

    if !block_fallback {
        expected_requests.extend([
            (Method::GET, "/fapi/v1/order".to_string()),
            (Method::GET, "/fapi/v1/order".to_string()),
        ]);
    }

    let requests_after_shutdown = requests.lock().clone();
    assert_eq!(requests_before_shutdown, expected_requests);
    assert_eq!(
        requests_after_shutdown[requests_before_shutdown.len()],
        (Method::GET, "/fapi/v1/order".to_string())
    );
    assert!(
        requests_after_shutdown[requests_before_shutdown.len()..]
            .iter()
            .all(|(method, _)| *method == Method::GET)
    );
    assert_eq!(
        shutdown_error.to_string(),
        "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"O-20260922-160119-V2-000-8\"]; venue orders may remain open"
    );
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
}

#[rstest]
#[tokio::test]
async fn test_cooldown_rejects_submit_without_late_send(#[values(429_u16, 418)] status: u16) {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx, cache) =
        create_test_execution_client(url.clone(), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let throttle = BinanceRawFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(url.clone()),
        None,
        None,
        None,
    )
    .unwrap();

    let blocked = throttle
        .post::<_, serde_json::Value>(
            "cooldown",
            Some(&HashMap::from([("status", status)])),
            None,
            true,
            true,
        )
        .await;
    let expires = tokio::time::Instant::now() + Duration::from_millis(2100);
    let client_order_id = ClientOrderId::from("cooldown-submit-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    client.submit_order(submit_order_command(&order)).unwrap();
    let submitted = recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Submitted(event)) if event.client_order_id == client_order_id
    )).await;

    let ExecutionEvent::Order(submitted) = submitted else {
        panic!("expected submitted event")
    };

    cache.borrow_mut().update_order(&submitted).unwrap();
    let rejected = tokio::time::timeout(Duration::from_millis(250), recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.client_order_id == client_order_id
    ))).await.unwrap();

    let ExecutionEvent::Order(rejected @ OrderEventAny::Rejected(_)) = rejected else {
        panic!("expected rejected event")
    };

    cache.borrow_mut().update_order(&rejected).unwrap();
    let before_expiry = request_count.load(Ordering::Relaxed);
    tokio::time::sleep_until(expires).await;
    let after_expiry = request_count.load(Ordering::Relaxed);
    let fresh = add_limit_order_to_cache(&cache, ClientOrderId::from("fresh-command-002"));
    client.submit_order(submit_order_command(&fresh)).unwrap();
    wait_for_command_requests(&request_count, 1).await;
    client.disconnect().await.unwrap();

    assert!(blocked.is_err());
    assert!(!client.retain_unresolved_submissions());
    assert_eq!(before_expiry, 0);
    assert_eq!(after_expiry, 0);
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Rejected
    );

    let OrderEventAny::Rejected(rejected) = rejected else {
        unreachable!()
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(rejected.instrument_id, order.instrument_id());
    assert_eq!(rejected.strategy_id, order.strategy_id());
    assert_eq!(
        rejected.reason,
        "submit-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
    );
}

#[rstest]
#[tokio::test]
async fn test_connect_loads_instruments_and_account() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();

    assert!(client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_disconnect_sets_state() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_disconnect_succeeds_when_listen_key_is_already_absent() {
    let closes = Arc::new(AtomicUsize::new(0));
    let close_count = closes.clone();
    let router = create_exec_test_router().layer(middleware::from_fn(
        move |request: Request, next: Next| {
            let count = close_count.clone();
            async move {
                if request.method() == Method::DELETE
                    && request.uri().path() == "/fapi/v1/listenKey"
                {
                    count.fetch_add(1, Ordering::SeqCst);
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({"code": -1125, "msg": "This listenKey does not exist."})),
                    )
                        .into_response();
                }
                next.run(request).await
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{address}"), format!("ws://{address}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert_eq!(closes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[rstest]
#[case(BinanceProductType::UsdM, "BTCUSDT", "ETHUSDT", "fapi")]
#[case(BinanceProductType::CoinM, "BTCUSD_PERP", "ETHUSD_PERP", "dapi")]
#[tokio::test]
async fn test_futures_settings_rejected_before_account_requests(
    #[case] product_type: BinanceProductType,
    #[case] symbol: &str,
    #[case] other: &str,
    #[case] api: &str,
    #[values(false, true)] use_factory: bool,
) {
    let (addr, requests) =
        start_exec_test_server_with_settings_reject("Leverage 17 is not valid").await;

    let mut config = BinanceExecutionClientConfig {
        product_type,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        use_ws_trading: false,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        futures_leverages: Some(HashMap::from([(symbol.to_string(), 17)])),
        futures_margin_types: Some(HashMap::from([
            (symbol.to_string(), BinanceMarginType::Cross),
            (other.to_string(), BinanceMarginType::Unknown),
        ])),
        ..Default::default()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, config.account_id);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let error = match create_test_execution_client_from_config(&config, cache.clone(), use_factory)
    {
        Err(e) => e,
        Ok(mut client) => {
            let _ = client.connect().await;
            panic!(
                "invalid margin type reached startup with {} requests",
                requests.lock().len()
            );
        }
    };

    assert_eq!(
        error.to_string(),
        format!("futures_margin_types[{other:?}] must specify cross or isolated margin")
    );
    assert!(requests.lock().is_empty());

    config.futures_margin_types.as_mut().unwrap().remove(other);
    let mut client = create_test_execution_client_from_config(&config, cache, use_factory).unwrap();
    client.connect().await.unwrap();
    assert!(client.is_connected());
    client.disconnect().await.unwrap();

    let requests = requests.lock();
    let settings: Vec<_> = requests
        .iter()
        .filter(|uri| uri.path().ends_with("/leverage") || uri.path().ends_with("/marginType"))
        .collect();
    assert_eq!(settings.len(), 2);
    assert_eq!(settings[0].path(), format!("/{api}/v1/leverage"));
    assert_eq!(settings[1].path(), format!("/{api}/v1/marginType"));
    let Query(leverage) = Query::<HashMap<String, String>>::try_from_uri(settings[0]).unwrap();
    let Query(margin) = Query::<HashMap<String, String>>::try_from_uri(settings[1]).unwrap();
    assert_eq!(leverage["symbol"], symbol);
    assert_eq!(leverage["leverage"], "17");
    assert_eq!(margin["symbol"], symbol);
    assert_eq!(margin["marginType"], "CROSSED");
}

#[rstest]
#[tokio::test]
async fn test_connect_succeeds_when_set_leverage_rejected() {
    let (addr, _requests) =
        start_exec_test_server_with_settings_reject("Leverage 75 is not valid").await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let leverages = HashMap::from([("BTCUSDT".to_string(), 75)]);
    let (mut client, _rx, cache) =
        create_test_execution_client_with_leverages(base_url_http, base_url_ws, Some(leverages));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();

    assert!(client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_submit_order_generates_submitted_event() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("test-order-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,  // expire_time
        true,  // post_only
        false, // reduce_only
        false, // quote_quantity
        None,  // display_qty
        None,  // emulation_trigger
        None,  // trigger_instrument_id
        None,  // contingency_type
        None,  // order_list_id
        None,  // linked_order_ids
        None,  // parent_order_id
        None,  // exec_algorithm_id
        None,  // exec_algorithm_params
        None,  // exec_spawn_id
        None,  // tags
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);

    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let submit_cmd = SubmitOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        order_any.client_order_id(),
        order_any.init_event().clone(),
        None, // exec_algorithm_id
        None, // position_id
        None, // params
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(submit_cmd).unwrap();

    // Futures HTTP submit emits OrderSubmitted synchronously;
    // OrderAccepted arrives via the WS user data stream
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_submit_usdm_gtd_order_encodes_expiry_over_http() {
    let (addr, captured_query) = start_exec_test_server_with_order_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let expire_time = valid_gtd_expire_time();
    let order =
        add_gtd_limit_order_to_cache(&cache, ClientOrderId::new("gtd-http-test-001"), expire_time);
    client.submit_order(submit_order_command(&order)).unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();
            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    let expected_expiry = expire_time.as_millis().to_string();
    assert_eq!(query.get("timeInForce").map(String::as_str), Some("GTD"));
    assert_eq!(
        query.get("goodTillDate").map(String::as_str),
        Some(expected_expiry.as_str()),
    );
}

#[rstest]
#[case::rpi(true, true, "RPI")]
#[case::post_only(false, true, "GTX")]
#[case::regular(false, false, "GTC")]
#[tokio::test]
async fn test_submit_order_maps_time_in_force_over_http(
    #[case] rpi: bool,
    #[case] post_only: bool,
    #[case] expected_time_in_force: &str,
) {
    let (addr, captured_query) = start_exec_test_server_with_order_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = add_limit_order_with_post_only_to_cache(
        &cache,
        ClientOrderId::new("time-in-force-http-test-001"),
        post_only,
    );
    let params = rpi.then(rpi_params);
    client
        .submit_order(submit_order_command_with_params(&order, params))
        .unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();
            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(
        query.get("timeInForce").map(String::as_str),
        Some(expected_time_in_force),
    );
}

#[rstest]
#[case::coin_m(
    BinanceProductType::CoinM,
    true,
    true,
    "rpi is only supported for Binance USD-M Futures"
)]
#[case::non_limit(
    BinanceProductType::UsdM,
    false,
    true,
    "rpi is only supported for LIMIT orders"
)]
#[case::missing_post_only(BinanceProductType::UsdM, true, false, "rpi requires post_only=true")]
#[tokio::test]
async fn test_submit_rpi_rejects_invalid_order_combinations(
    #[case] product_type: BinanceProductType,
    #[case] limit_order: bool,
    #[case] post_only: bool,
    #[case] expected_error: &str,
) {
    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        "http://127.0.0.1:1".to_string(),
        "ws://127.0.0.1:1/ws".to_string(),
        product_type,
    );
    client.start().unwrap();

    let client_order_id = ClientOrderId::new("rpi-invalid-order-test-001");
    let order = if limit_order {
        add_limit_order_with_post_only_to_cache(&cache, client_order_id, post_only)
    } else {
        add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Buy, false)
    };
    client
        .submit_order(submit_order_command_with_params(&order, Some(rpi_params())))
        .unwrap();

    let event = rx.try_recv().expect("OrderDenied expected");
    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("Expected OrderDenied, was {event:?}");
    };
    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.instrument_id, order.instrument_id());
    assert_eq!(denied.strategy_id, order.strategy_id());
    assert_eq!(denied.trader_id, order.trader_id());
    assert_eq!(
        denied.reason.as_str(),
        format!("VALIDATION_FAILED: {expected_error}")
    );
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_posts_batch_orders_for_independent_limits() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let first_order = add_limit_order_to_cache(&cache, ClientOrderId::new("list-limit-001"));
    let second_order = add_limit_order_to_cache(&cache, ClientOrderId::new("list-limit-002"));
    let orders = vec![first_order, second_order];

    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    let captured = wait_for_query(&captured_queries, "batchOrders").await;
    let batch_orders = captured
        .query
        .get("batchOrders")
        .expect("batchOrders query param");
    let batch: Vec<serde_json::Value> =
        serde_json::from_str(batch_orders).expect("batchOrders JSON");

    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0]["symbol"], "BTCUSDT");
    assert_eq!(batch[0]["side"], "BUY");
    assert_eq!(batch[0]["type"], "LIMIT");
    assert_eq!(batch[0]["timeInForce"], "GTX");
    assert!(
        batch[0]["newClientOrderId"]
            .as_str()
            .is_some_and(|value| value.contains("list-limit-001"))
    );
}

#[rstest]
#[case::single(false)]
#[case::list(true)]
#[tokio::test]
async fn test_submit_price_match_post_only_denied_before_request(#[case] as_list: bool) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let orders = vec![add_limit_order_with_post_only_to_cache(
        &cache,
        ClientOrderId::new("post-price-match-001"),
        true,
    )];

    let params = Params::new(
        [(
            "price_match".to_string(),
            serde_json::Value::String("OPPONENT_5".to_string()),
        )]
        .into(),
    );

    if as_list {
        let mut command = submit_order_list_command(&orders);
        command.params = Some(params);
        client.submit_order_list(command).unwrap();
    } else {
        client
            .submit_order(submit_order_command_with_params(&orders[0], Some(params)))
            .unwrap();
    }

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = rx.try_recv().unwrap() else {
        panic!("Expected order denial");
    };

    assert_eq!(denied.client_order_id, orders[0].client_order_id());
    assert_eq!(denied.reason.as_str(), "UNSUPPORTED_POST_ONLY");
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "order" && query.path != "batchOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_denies_rpi_without_batch_submit() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let orders = vec![
        add_limit_order_to_cache(&cache, ClientOrderId::new("list-rpi-001")),
        add_limit_order_to_cache(&cache, ClientOrderId::new("list-rpi-002")),
    ];
    let mut command = submit_order_list_command(&orders);
    command.params = Some(rpi_params());

    client.submit_order_list(command).unwrap();

    let expected_reason = "rpi is only supported for individual Binance Futures order submission";
    let mut denied_count = 0;
    wait_until_async(
        || {
            while let Ok(event) = rx.try_recv() {
                if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
                    assert_eq!(denied.reason.as_str(), expected_reason);
                    denied_count += 1;
                }
            }
            let done = denied_count == orders.len();
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "batchOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_hedge_order_rejects_custom_position_id_before_request() {
    let (addr, captured_query) =
        start_exec_test_server_with_order_capture_and_hedge_mode(true).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("custom-position-id-001"));
    let mut command = submit_order_command(&order);
    command.position_id = Some(PositionId::from("P-VIRTUAL-LONG"));

    client.submit_order(command).unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();
    let expected = std::slice::from_ref(&order);
    assert_eq!(events.len(), expected.len());
    for (event, order) in events.iter().zip(expected) {
        let OrderEventAny::Denied(denied) = event else {
            panic!("Expected OrderDenied, was {event:?}");
        };
        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.instrument_id, order.instrument_id());
        assert_eq!(denied.strategy_id, order.strategy_id());
        assert_eq!(denied.trader_id, order.trader_id());
        assert_eq!(
            denied.reason.as_str(),
            "INVALID_POSITION_ID: P-VIRTUAL-LONG; conflicts with canonical Binance Futures venue position ID BTCUSDT-PERP.BINANCE-LONG; omit position_id while use_position_ids=true, or set use_position_ids=false for virtual hedging"
        );
    }
    assert!(captured_query.lock().is_none());
}

#[rstest]
#[tokio::test]
async fn test_submit_hedge_order_list_rejects_custom_position_id_before_request() {
    let (addr, captured_queries) =
        start_exec_test_server_with_query_capture_and_responses_and_hedge_mode(
            CommandResponses::default(),
            ReportFixtureMode::Empty,
            true,
        )
        .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let orders = vec![
        add_limit_order_to_cache(&cache, ClientOrderId::new("custom-position-list-001")),
        add_limit_order_to_cache(&cache, ClientOrderId::new("custom-position-list-002")),
    ];
    let mut command = submit_order_list_command(&orders);
    command.position_id = Some(PositionId::from("P-VIRTUAL-LONG"));

    client.submit_order_list(command).unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();
    let expected = orders.as_slice();
    assert_eq!(events.len(), expected.len());
    for (event, order) in events.iter().zip(expected) {
        let OrderEventAny::Denied(denied) = event else {
            panic!("Expected OrderDenied, was {event:?}");
        };
        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.instrument_id, order.instrument_id());
        assert_eq!(denied.strategy_id, order.strategy_id());
        assert_eq!(denied.trader_id, order.trader_id());
        assert_eq!(
            denied.reason.as_str(),
            "INVALID_POSITION_ID: P-VIRTUAL-LONG; conflicts with canonical Binance Futures venue position ID BTCUSDT-PERP.BINANCE-LONG; omit position_id while use_position_ids=true, or set use_position_ids=false for virtual hedging"
        );
    }
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "batchOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_usdm_gtd_order_list_encodes_each_expiry() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let expire_time = valid_gtd_expire_time();
    let orders = vec![
        add_gtd_limit_order_to_cache(
            &cache,
            ClientOrderId::new("gtd-batch-test-001"),
            expire_time,
        ),
        add_gtd_limit_order_to_cache(
            &cache,
            ClientOrderId::new("gtd-batch-test-002"),
            expire_time,
        ),
    ];
    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    let captured = wait_for_query(&captured_queries, "batchOrders").await;
    let batch: Vec<serde_json::Value> = serde_json::from_str(
        captured
            .query
            .get("batchOrders")
            .expect("batchOrders query param"),
    )
    .unwrap();

    assert_eq!(batch.len(), 2);
    assert!(batch.iter().all(|item| item["timeInForce"] == "GTD"));
    assert!(
        batch
            .iter()
            .all(|item| item["goodTillDate"] == expire_time.as_millis())
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_denies_linked_conditional_orders_without_batch_submit() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let orders = add_linked_conditional_orders_to_cache(&cache);

    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    let mut denied_count = 0;
    wait_until_async(
        || {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, ExecutionEvent::Order(OrderEventAny::Denied(_))) {
                    denied_count += 1;
                }
            }
            let done = denied_count == 2;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "batchOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_trailing_stop_order_uses_activate_price_and_precise_callback_rate() {
    let (addr, captured_query) = start_exec_test_server_with_algo_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("trailing-stop-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let mut order = TrailingStopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        None,
        Price::from("10000.00"),
        TriggerType::MarkPrice,
        rust_decimal::Decimal::from(25),
        TrailingOffsetType::BasisPoints,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );
    order.activation_price = Some(Price::from("10000.00"));

    let order_any = OrderAny::TrailingStopMarket(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let submit_cmd = SubmitOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        order_any.init_event().clone(),
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(submit_cmd).unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();

            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(query.get("type"), Some(&"TRAILING_STOP_MARKET".to_string()));
    assert_eq!(query.get("activatePrice"), Some(&"10000.00".to_string()));
    assert_eq!(query.get("callbackRate"), Some(&"0.25".to_string()));
    assert_eq!(query.get("reduceOnly"), Some(&"true".to_string()));
    assert!(!query.contains_key("triggerPrice"));
    assert!(!query.contains_key("activationPrice"));
}

#[rstest]
#[tokio::test]
async fn test_submit_algo_order_in_hedge_mode_omits_reduce_only() {
    let (addr, captured_query) =
        start_exec_test_server_with_algo_capture_and_hedge_mode(true).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("hedge-trailing-stop-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let mut order = TrailingStopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        None,
        Price::from("10000.00"),
        TriggerType::MarkPrice,
        rust_decimal::Decimal::from(25),
        TrailingOffsetType::BasisPoints,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );
    order.activation_price = Some(Price::from("10000.00"));

    let order_any = OrderAny::TrailingStopMarket(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let submit_cmd = SubmitOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        order_any.init_event().clone(),
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order(submit_cmd).unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();

            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(query.get("positionSide"), Some(&"LONG".to_string()));
    assert!(!query.contains_key("reduceOnly"));
}

#[rstest]
#[case::close_long_leg(OrderSide::Sell, "LONG")]
#[case::close_short_leg(OrderSide::Buy, "SHORT")]
#[tokio::test]
async fn test_submit_close_position_in_hedge_mode_emits_closing_position_side(
    #[case] order_side: OrderSide,
    #[case] expected_position_side: &'static str,
) {
    let (addr, captured_query) =
        start_exec_test_server_with_algo_capture_and_hedge_mode(true).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("hedge-close-position-test-001");
    let order_any = add_stop_market_order_to_cache(&cache, client_order_id, order_side, true);

    client
        .submit_order(submit_order_command_with_params(
            &order_any,
            Some(close_position_params()),
        ))
        .unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();

            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(query.get("closePosition").map(String::as_str), Some("true"));
    assert_eq!(
        query.get("positionSide").map(String::as_str),
        Some(expected_position_side),
    );
    assert!(!query.contains_key("reduceOnly"));
    assert!(!query.contains_key("quantity"));
}

#[rstest]
#[case::hedge(true)]
#[case::one_way(false)]
#[tokio::test]
async fn test_submit_close_position_translates_reduce_only_intent(#[case] hedge_mode: bool) {
    let (addr, captured_query) =
        start_exec_test_server_with_algo_capture_and_hedge_mode(hedge_mode).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("hedge-close-position-reduce-only-001");
    let order_any = add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Sell, true);

    client
        .submit_order(submit_order_command_with_params(
            &order_any,
            Some(close_position_params()),
        ))
        .unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();

            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(query.get("closePosition").map(String::as_str), Some("true"));
    assert!(!query.contains_key("reduceOnly"));
    assert!(!query.contains_key("quantity"));
}

#[rstest]
#[tokio::test]
async fn test_submit_close_position_requires_reduce_only_intent() {
    let (addr, captured_query) =
        start_exec_test_server_with_algo_capture_and_hedge_mode(false).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("close-position-without-reduce-only-001");
    let order = add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Sell, false);

    client
        .submit_order(submit_order_command_with_params(
            &order,
            Some(close_position_params()),
        ))
        .unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1);
    let OrderEventAny::Denied(denied) = &events[0] else {
        panic!("Expected OrderDenied, was {:?}", events[0]);
    };
    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.instrument_id, order.instrument_id());
    assert_eq!(denied.strategy_id, order.strategy_id());
    assert_eq!(denied.trader_id, order.trader_id());
    assert_eq!(
        denied.reason.as_str(),
        "VALIDATION_FAILED: `close_position` requires `reduce_only=true` on the Nautilus order"
    );
    assert!(captured_query.lock().is_none());
}

/// An explicit-quantity hedge-mode exit is close-only purely by virtue of its
/// `positionSide`, and that side is selected by the internal `reduce_only` flag.
/// Leaving the flag unset to avoid the forbidden wire field therefore emits the
/// *opening* leg and adds exposure instead of removing it.
#[rstest]
#[case::sell_opens_short_without_reduce_only(OrderSide::Sell, false, "SHORT")]
#[case::sell_closes_long_with_reduce_only(OrderSide::Sell, true, "LONG")]
#[case::buy_opens_long_without_reduce_only(OrderSide::Buy, false, "LONG")]
#[case::buy_closes_short_with_reduce_only(OrderSide::Buy, true, "SHORT")]
#[tokio::test]
async fn test_submit_partial_exit_position_side_follows_reduce_only(
    #[case] order_side: OrderSide,
    #[case] reduce_only: bool,
    #[case] expected_position_side: &'static str,
) {
    let (addr, captured_query) =
        start_exec_test_server_with_algo_capture_and_hedge_mode(true).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("hedge-partial-exit-test-001");
    let order_any =
        add_stop_market_order_to_cache(&cache, client_order_id, order_side, reduce_only);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();

            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(
        query.get("positionSide").map(String::as_str),
        Some(expected_position_side),
    );
    assert_eq!(query.get("quantity").map(String::as_str), Some("0.001"));
    assert!(!query.contains_key("reduceOnly"));
    assert!(!query.contains_key("closePosition"));
}

#[rstest]
#[tokio::test]
async fn test_submit_algo_order_preserves_time_in_force_over_http() {
    let (addr, captured_query) = start_exec_test_server_with_algo_capture().await;
    let client = BinanceFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Testnet,
        get_atomic_clock_realtime(),
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(format!("http://{addr}")),
        None,
        Some(5),
        None,
        false,
    )
    .unwrap();
    client.request_instruments().await.unwrap();

    client
        .submit_algo_order(
            AccountId::from("BINANCE-001"),
            test_instrument_id(),
            ClientOrderId::from("ordinary-stop"),
            OrderSide::Sell,
            OrderType::StopLimit,
            Quantity::from("0.001"),
            TimeInForce::Ioc,
            Some(Price::from("49000.0")),
            Some(Price::from("50000.0")),
            true,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let query = captured_query.lock().take().unwrap();
    assert_eq!(query["timeInForce"], "IOC");
    assert_eq!(query["reduceOnly"], "true");
    assert!(!query.contains_key("closePosition"));
}

#[rstest]
#[case::maker(true, TimeInForce::Gtc, true, "GTX")]
#[case::ordinary(false, TimeInForce::Gtc, true, "GTC")]
#[case::local_gtd(true, TimeInForce::Gtd, false, "GTX")]
#[tokio::test]
async fn test_submit_conditional_limit_time_in_force(
    #[case] post_only: bool,
    #[case] time_in_force: TimeInForce,
    #[case] use_gtd: bool,
    #[case] expected: &str,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
    #[values(OrderType::StopLimit, OrderType::LimitIfTouched)] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let (instrument, symbol, qty, path) = match product {
        BinanceProductType::UsdM => (
            "BTCUSDT-PERP.BINANCE",
            "BTCUSDT",
            "0.001",
            "/fapi/v1/algoOrder",
        ),
        BinanceProductType::CoinM => (
            "BTCUSD_260925.BINANCE",
            "BTCUSD_260925",
            "1",
            "/dapi/v1/algoOrder",
        ),
        _ => unreachable!(),
    };

    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let router = create_exec_test_router().route(
        path,
        post(
            move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response();
                }

                tx.send(query).unwrap();
                json_response(&load_fixture("algo_order_response.json"))
            },
        ),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let config = BinanceExecutionClientConfig {
        account_id: AccountId::from("BINANCE-001"),
        product_type: product,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        use_ws_trading: false,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        use_gtd,
        ..Default::default()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);
    let mut client =
        create_test_execution_client_from_config(&config, cache.clone(), false).unwrap();
    add_test_account_to_cache(&cache, config.account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let trigger = if side == OrderSide::Buy {
        "49000.0"
    } else {
        "51000.0"
    };

    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(InstrumentId::from(instrument))
        .client_order_id(ClientOrderId::from("conditional-limit"))
        .side(side)
        .quantity(Quantity::from(qty))
        .price(Price::from("50000.0"))
        .trigger_price(Price::from(trigger))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(time_in_force)
        .post_only(post_only);

    if time_in_force == TimeInForce::Gtd {
        builder.expire_time(valid_gtd_expire_time());
    }

    let order = builder.build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let command = submit_order_command(&order);
    let command_id = command.command_id;
    client.submit_order(command).unwrap();

    let ExecutionEvent::Order(event) = recv_until(&mut rx, is_order_or_report).await else {
        panic!("Expected an order event");
    };

    assert_eq!(event.client_order_id(), order.client_order_id());
    assert_eq!(event.causation_id(), Some(command_id));

    assert!(matches!(event, OrderEventAny::Submitted(_)));
    let query = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();

    let kind = if order_type == OrderType::StopLimit {
        "STOP"
    } else {
        "TAKE_PROFIT"
    };

    assert_eq!(query["symbol"], symbol);
    assert_eq!(query["side"], side.to_string());
    assert_eq!(query["type"], kind);
    assert_eq!(query["algoType"], "CONDITIONAL");
    assert_eq!(query["timeInForce"], expected);
    assert_eq!(query["quantity"], qty);
    assert_eq!(query["price"], "50000.0");
    assert_eq!(query["triggerPrice"], trigger);
    assert_eq!(query["workingType"], "MARK_PRICE");
    assert!(!query.contains_key("goodTillDate"));
}

#[rstest]
#[tokio::test]
async fn test_submit_usdm_gtd_algo_uses_http_when_ws_trading_is_active() {
    let (addr, captured_query, captured_ws_trading_messages) =
        start_exec_test_server_with_gtd_algo_and_ws_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");
    let (mut client, _rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let expire_time = valid_gtd_expire_time();
    let order = add_gtd_stop_limit_order_to_cache(
        &cache,
        ClientOrderId::new("gtd-algo-http-test-001"),
        expire_time,
    );
    client.submit_order(submit_order_command(&order)).unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();
            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    let expected_expiry = expire_time.as_millis().to_string();
    assert_eq!(query.get("type").map(String::as_str), Some("STOP"));
    assert_eq!(query.get("timeInForce").map(String::as_str), Some("GTD"));
    assert_eq!(
        query.get("goodTillDate").map(String::as_str),
        Some(expected_expiry.as_str()),
    );
    assert!(captured_ws_trading_messages.lock().is_empty());
}

#[rstest]
#[case::one_way(false, None, Some("true"))]
#[case::hedge(true, Some("LONG"), None)]
#[tokio::test]
async fn test_submit_reduce_only_limit_order_respects_position_mode(
    #[case] hedge_mode: bool,
    #[case] expected_position_side: Option<&'static str>,
    #[case] expected_reduce_only: Option<&'static str>,
) {
    let (addr, captured_query) =
        start_exec_test_server_with_order_capture_and_hedge_mode(hedge_mode).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("reduce-only-limit-test-001");
    let order_any = add_reduce_only_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();

            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(
        query.get("positionSide").map(String::as_str),
        expected_position_side
    );
    assert_eq!(
        query.get("reduceOnly").map(String::as_str),
        expected_reduce_only
    );
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_completes() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let cancel_all_cmd = CancelAllOrders::new(
        TraderId::from("TESTER-001"),
        Some(*BINANCE_CLIENT_ID),
        StrategyId::from("TEST-STRATEGY"),
        instrument_id,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    // Futures cancel_all returns success code via HTTP; cancel events arrive through WS
    let result = client.cancel_all_orders(cancel_all_cmd);
    result.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsided_cancel_all_hits_cancel_all_endpoint() {
    let (client, mut rx, _cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    while rx.try_recv().is_ok() {}

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            None,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    // Must bypass the cache-driven sided path
    wait_for_command_requests(&request_count, 1).await;
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_completes() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("cancel-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any, None, None, false)
        .unwrap();

    let cancel_cmd = CancelOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("12345")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    // Futures cancel queues an async HTTP task. The actual OrderCanceled event
    // arrives via the WS user data stream, which this mock does not simulate.
    // We verify the command is accepted and the HTTP request completes without error.
    let result = client.cancel_order(cancel_cmd);
    result.unwrap();
}

#[rstest]
#[case::http_first(false, false, None, "0.002", "51000.00")]
#[case::stream_first(true, false, None, "0.002", "51000.00")]
#[case::same_millisecond(true, false, Some(0), "0.002", "51000.00")]
#[case::older_http(true, false, Some(1), "0.003", "52000.00")]
#[case::terminal(true, true, None, "0.002", "51000.00")]
#[tokio::test]
async fn test_modify_order_http_and_stream_emit_once(
    #[case] stream_first: bool,
    #[case] terminal: bool,
    #[case] stream_offset_ms: Option<u64>,
    #[case] quantity: &str,
    #[case] price: &str,
) {
    let (addr, injector) = start_injectable_test_server().await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let cid = ClientOrderId::from("amend-once");
    let order = add_limit_order_to_cache(&cache, cid);
    client.submit_order(submit_order_command(&order)).unwrap();
    recv_until(&mut rx, |e| {
        matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_)))
    })
    .await;
    let mut update: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    update["o"]["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_FUTURES_BROKER_ID));
    update["o"]["o"] = json!("LIMIT");
    update["o"]["ot"] = json!("LIMIT");
    update["o"]["sp"] = json!("0");
    update["o"]["ps"] = json!("BOTH");
    update["o"]["x"] = json!("AMENDMENT");
    update["o"]["i"] = json!(12_345_678);
    update["o"]["q"] = json!(quantity);
    update["o"]["p"] = json!(price);
    let http_ts = 1_625_474_304_765_u64;

    if let Some(offset) = stream_offset_ms {
        update["T"] = json!(http_ts + offset);
        update["E"] = update["T"].clone();
        update["o"]["T"] = update["T"].clone();
    }

    let mut command = modify_order_command(cid);
    command.venue_order_id = Some(VenueOrderId::from("12345678"));

    if stream_first {
        injector.send(update.to_string()).unwrap();
    } else {
        client.modify_order(command.clone()).unwrap();
    }
    let event = recv_until(&mut rx, |e| {
        matches!(e, ExecutionEvent::Order(OrderEventAny::Updated(_)))
    })
    .await;

    if terminal {
        update["o"]["x"] = json!("CANCELED");
        update["o"]["X"] = json!("CANCELED");
        injector.send(update.to_string()).unwrap();
        recv_until(&mut rx, |e| {
            matches!(e, ExecutionEvent::Order(OrderEventAny::Canceled(_)))
        })
        .await;
    }

    if stream_first {
        client.modify_order(command).unwrap();
    } else {
        injector.send(update.to_string()).unwrap();
    }
    injector.send(update.to_string()).unwrap();
    assert_no_order_event_matching(&mut rx, |e| {
        matches!(
            e,
            OrderEventAny::Updated(_) | OrderEventAny::ModifyRejected(_)
        )
    })
    .await;
    let ExecutionEvent::Order(OrderEventAny::Updated(event)) = event else {
        unreachable!()
    };
    assert_eq!(event.client_order_id, cid);
    assert_eq!(event.venue_order_id, Some(VenueOrderId::from("12345678")));
    assert_eq!(event.quantity, Quantity::from(quantity));
    assert_eq!(event.price, Some(Price::from(price)));

    if !stream_first {
        assert_eq!(event.ts_event, UnixNanos::from_millis(http_ts));
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::upsize("0.005", "0.004", false)]
#[case::at_cached_quantity("0.005", "0.002", false)]
#[case::original_size("0.006", "0.004", false)]
#[case::older_reply("0.005", "0.004", true)]
#[tokio::test]
async fn test_modify_order_after_query_reduction(
    #[case] quantity: &str,
    #[case] filled: &'static str,
    #[case] older_reply: bool,
) {
    let delay = Arc::new(SnapshotDelay::default());
    let modify = delay.clone();
    let ts = get_atomic_clock_realtime().get_time_ns().as_millis() as i64 - 30_000;

    let router = create_exec_test_router().layer(middleware::from_fn(
        move |request: Request, next: Next| {
            let modify = modify.clone();

            async move {
                if request.uri().path() == "/fapi/v1/order" {
                    let mut response = load_fixture("order_response.json");
                    response["origQty"] = json!("0.002");
                    response["updateTime"] = json!(ts);

                    if request.method() == Method::PUT {
                        let Query(query) =
                            Query::<HashMap<String, String>>::try_from_uri(request.uri()).unwrap();
                        response = amended_order_response(&json!(query));
                        response["updateTime"] = json!(if older_reply { ts - 1 } else { ts + 1 });
                        modify.requested.notify_one();
                        modify.release.notified().await;
                    }

                    return json_response(&response);
                }

                if request.uri().path() == "/fapi/v1/userTrades" {
                    let mut trade = snapshot_fill("BTCUSDT", 12_345_678, 12_345_679, ts + 2);
                    trade["positionSide"] = json!("BOTH");
                    trade["price"] = json!("50000.00");
                    trade["qty"] = json!(filled);
                    trade["quoteQty"] = json!(if filled == "0.002" {
                        "100.00"
                    } else {
                        "200.00"
                    });
                    return json_response(&json!([trade]));
                }

                next.run(request).await
            }
        },
    ));

    let (router, injector) = with_ws_injector(router);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    let id = ClientOrderId::from("testOrder123");
    let venue_id = VenueOrderId::from("12345678");
    let account = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.006"))
        .price(Price::from("50000.00"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account, venue_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    let fills = position_fill_command(&client, test_instrument_id()).await;
    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            id,
            Some(venue_id),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            None,
            None,
            None,
        ))
        .unwrap();
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));

    let ExecutionEvent::Report(report @ ExecutionReport::Order(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected the working order");
    };

    manager.reconcile_execution_report(&report, &engine);
    assert_eq!(
        cache.borrow().order(&id).unwrap().quantity(),
        Quantity::from("0.002")
    );

    let mut command = modify_order_command(id);
    command.venue_order_id = Some(venue_id);
    command.quantity = Some(Quantity::from(quantity));
    command.price = Some(Price::from("50000.00"));
    let pending = OrderPendingUpdateSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .account_id(account)
        .venue_order_id(venue_id)
        .quantity(Quantity::from(quantity))
        .causation_id(command.command_id)
        .build();
    manager.process_order_event(&OrderEventAny::PendingUpdate(pending), &engine);
    engine
        .borrow_mut()
        .execute(TradingCommand::ModifyOrder(command));
    tokio::time::timeout(Duration::from_secs(5), delay.requested.notified())
        .await
        .unwrap();

    if older_reply {
        delay.release.notify_one();
        assert_no_order_event_matching(&mut rx, |e| matches!(e, OrderEventAny::Updated(_))).await;
        assert_eq!(
            cache.borrow().order(&id).unwrap().quantity(),
            Quantity::from("0.002")
        );
        return;
    }

    let mut canceled: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    canceled["T"] = json!(ts + 3);
    canceled["E"] = json!(ts + 4);
    canceled["o"]["T"] = json!(ts + 3);
    canceled["o"]["c"] = json!(id.as_str());
    canceled["o"]["i"] = json!(12_345_678);
    canceled["o"]["o"] = json!("LIMIT");
    canceled["o"]["ot"] = json!("LIMIT");
    canceled["o"]["ps"] = json!("BOTH");
    canceled["o"]["sp"] = json!("0");
    canceled["o"]["x"] = json!("CANCELED");
    canceled["o"]["X"] = json!("CANCELED");
    canceled["o"]["p"] = json!("50000.00");
    canceled["o"]["q"] = json!(quantity);
    canceled["o"]["z"] = json!(filled);
    injector.send(canceled.to_string()).unwrap();

    let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected the missed upsize before cancellation");
    };

    manager.process_order_event(&update, &engine);
    assert_eq!(
        cache.borrow().order(&id).unwrap().quantity(),
        Quantity::from(quantity)
    );

    let ExecutionEvent::Order(cancel @ OrderEventAny::Canceled(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected cancellation");
    };

    manager.process_order_event(&cancel, &engine);
    delay.release.notify_one();
    assert_no_order_event_matching(&mut rx, |e| matches!(e, OrderEventAny::Updated(_))).await;
    let task = engine
        .borrow()
        .get_client(&BINANCE_CLIENT_ID)
        .unwrap()
        .generate_fill_reports_task(&fills)
        .unwrap();
    let [fill] = run_report_task(task)
        .await
        .unwrap()
        .try_into()
        .expect("Expected one fill");
    assert_eq!(fill.venue_order_id, venue_id);
    assert_eq!(fill.last_qty, Quantity::from(filled));
    assert_eq!(fill.last_px, Price::from("50000.00"));
    assert_eq!(fill.commission, Money::from("0.01 USDT"));
    let report = ExecutionReport::Fill(Box::new(fill));
    manager.reconcile_execution_report(&report, &engine);
    manager.reconcile_execution_report(&report, &engine);
    let order = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(order.filled_qty(), Quantity::from(filled));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345679")]);
    assert_eq!(order.avg_px(), Some(dec!(50000.00)));
    assert_eq!(
        order.commissions()[&Currency::USDT()],
        Money::from("0.01 USDT")
    );
    assert_eq!(order.quantity(), Quantity::from(quantity));
    assert_eq!(order.status(), OrderStatus::Canceled);
}

#[tokio::test]
async fn test_late_modify_rejection_before_acceptance() {
    let request_received = Arc::new(tokio::sync::Notify::new());
    let release_rejection = Arc::new(tokio::sync::Notify::new());
    let queries = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));

    let router = create_exec_test_router().layer(middleware::from_fn({
        let request_received = request_received.clone();
        let release_rejection = release_rejection.clone();
        let queries = queries.clone();
        move |request: Request, next: Next| {
            let request_received = request_received.clone();
            let release_rejection = release_rejection.clone();
            let queries = queries.clone();
            async move {
                if request.method() == Method::PUT && request.uri().path() == "/fapi/v1/order" {
                    let Query(query) =
                        Query::<HashMap<String, String>>::try_from_uri(request.uri()).unwrap();
                    let first = queries.lock().is_empty();
                    queries.lock().push(query.clone());

                    if first {
                        request_received.notify_one();
                        release_rejection.notified().await;
                        return command_response(
                            CommandResponse::VenueReject {
                                code: -4014,
                                msg: "Price not increased by tick size",
                            },
                            &serde_json::Value::Null,
                        );
                    }

                    let mut response = load_fixture("order_response.json");
                    response["origQty"] = json!(query["quantity"]);
                    response["price"] = json!(query["price"]);
                    response["clientOrderId"] = json!(query["origClientOrderId"]);
                    return json_response(&response);
                }

                next.run(request).await
            }
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();
    let cid = ClientOrderId::from("late-amend-submitted");
    let order = add_limit_order_to_cache(&cache, cid);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    engine.execute(TradingCommand::SubmitOrder(submit_order_command(&order)));

    let ExecutionEvent::Order(submitted) = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_)))
    })
    .await
    else {
        unreachable!()
    };

    engine.process(&submitted);
    assert_eq!(
        cache.borrow().order(&cid).unwrap().status(),
        OrderStatus::Submitted
    );
    assert_eq!(cache.borrow().order(&cid).unwrap().venue_order_id(), None);
    let mut first = modify_order_command(cid);
    first.venue_order_id = None;
    first.quantity = Some(Quantity::from("0.003"));
    first.price = Some(Price::from("52000.00"));
    let mut second = modify_order_command(cid);
    second.venue_order_id = None;

    engine.process(&OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(cid)
            .account_id(account_id)
            .causation_id(second.command_id)
            .build(),
    ));

    engine.execute(TradingCommand::ModifyOrder(first));
    tokio::time::timeout(Duration::from_secs(5), request_received.notified())
        .await
        .unwrap();
    engine.execute(TradingCommand::ModifyOrder(second));

    let ExecutionEvent::Order(updated) = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_)))
    })
    .await
    else {
        unreachable!()
    };

    engine.process(&updated);
    assert_eq!(
        cache.borrow().order(&cid).unwrap().status(),
        OrderStatus::Submitted
    );
    assert_eq!(cache.borrow().order(&cid).unwrap().last_event(), &updated);

    release_rejection.notify_one();

    let ExecutionEvent::Order(rejected) = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))
        )
    })
    .await
    else {
        unreachable!()
    };

    engine.process(&rejected);

    {
        let cache = cache.borrow();
        let cached = cache.order(&cid).unwrap();
        assert_eq!(cached.status(), OrderStatus::Submitted);
        assert_eq!(cached.quantity(), Quantity::from("0.002"));
        assert_eq!(cached.price(), Some(Price::from("51000.00")));
        assert_eq!(
            cached.venue_order_id(),
            Some(VenueOrderId::from("12345678"))
        );
        assert_eq!(cached.last_event(), &rejected);
        assert_eq!(cached.events().len(), 5);
    }

    let queries = queries.lock().clone();
    assert_eq!(queries.len(), 2);
    let encoded = encode_broker_id(&cid, BINANCE_NAUTILUS_FUTURES_BROKER_ID);

    for (query, quantity, price) in [
        (&queries[0], "0.003", "52000.00"),
        (&queries[1], "0.002", "51000.00"),
    ] {
        assert_eq!(query.get("origClientOrderId"), Some(&encoded));
        assert!(!query.contains_key("orderId"));
        assert_eq!(query["quantity"], quantity);
        assert_eq!(query["price"], price);
    }

    engine.disconnect().await.unwrap();
    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_modify_order_completes() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("modify-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any, None, None, false)
        .unwrap();

    let modify_cmd = ModifyOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.002")),
        Some(Price::from("51000.00")),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(modify_cmd).unwrap();

    // Futures modify_order HTTP path emits OrderUpdated on success
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Updated(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_submit_failure_does_not_emit_order_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-submit-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[case(
    BINANCE_UNEXPECTED_RESPONSE_CODE,
    "An unexpected response was received from the message bus"
)]
#[case(
    BINANCE_STATUS_UNKNOWN_CODE,
    "Timeout waiting for response from backend server"
)]
#[tokio::test]
async fn test_unknown_status_submit_rejection_does_not_emit_order_rejected(
    #[case] code: i64,
    #[case] msg: &'static str,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject { code, msg },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("status-unknown-submit-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_explicit_venue_submit_rejection_emits_order_rejected() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2010,
                msg: "Order would immediately match and take",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-submit-reject-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("Order would immediately match"));
        }
        other => panic!("Expected Rejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_cancel_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-cancel-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[case::usdm_single(
    BinanceProductType::UsdM,
    "BTCUSDT-PERP.BINANCE",
    "single",
    false,
    true
)]
#[case::usdm_late_accept(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "single", true, true)]
#[case::usdm_batch(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "batch", false, true)]
#[case::usdm_all(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "all", false, true)]
#[case::coinm_single(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "single",
    false,
    true
)]
#[case::coinm_late_accept(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "single",
    true,
    true
)]
#[case::coinm_batch(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "batch",
    false,
    true
)]
#[case::coinm_all(BinanceProductType::CoinM, "BTCUSD_260925.BINANCE", "all", false, true)]
#[case::usdm_recovered_single(
    BinanceProductType::UsdM,
    "BTCUSDT-PERP.BINANCE",
    "single",
    false,
    false
)]
#[case::usdm_recovered_batch(
    BinanceProductType::UsdM,
    "BTCUSDT-PERP.BINANCE",
    "batch",
    false,
    false
)]
#[case::usdm_recovered_all(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "all", false, false)]
#[case::coinm_recovered_single(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "single",
    false,
    false
)]
#[case::coinm_recovered_batch(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "batch",
    false,
    false
)]
#[case::coinm_recovered_all(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "all",
    false,
    false
)]
#[tokio::test]
async fn test_shutdown_reports_ambiguous_cancel_until_terminal_evidence(
    #[case] product_type: BinanceProductType,
    #[case] instrument: &str,
    #[case] operation: &str,
    #[case] late_accept: bool,
    #[case] submitted: bool,
    #[values(false, true)] terminal: bool,
    #[values(
        CommandResponse::AmbiguousFailure,
        CommandResponse::TransportFailure,
        CommandResponse::DelayedSuccess
    )]
    failure: CommandResponse,
) {
    let (addr, request_count) = start_exec_test_server_with_command_responses(CommandResponses {
        cancel: failure,
        cancel_all: failure,
        batch_cancel: failure,
        ..Default::default()
    })
    .await;

    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::from("shutdown-cancel-001");
    let venue_order_id = VenueOrderId::from("12345");
    let instrument_id = InstrumentId::from(instrument);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(Quantity::from("1"))
        .price(Price::from("50000.0"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();

    if submitted {
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
    }

    let OrderEventAny::Accepted(mut accepted) =
        TestOrderEventStubs::accepted(&order, account_id, venue_order_id)
    else {
        panic!("Expected acceptance stub")
    };

    accepted.reconciliation = !submitted;
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();

    let control_id = ClientOrderId::from("uncanceled-order-001");
    let control = add_limit_order_for_instrument_to_cache(&cache, instrument_id, control_id);
    cache
        .borrow_mut()
        .claim_order_clients(&[(control_id, *BINANCE_CLIENT_ID)])
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&control, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &control,
            account_id,
            VenueOrderId::from("67890"),
        ))
        .unwrap();
    let control_before = cache.borrow().order_owned(&control_id);

    let mut foreign_before = Vec::new();

    for (id, venue_id, owner, strategy_id) in [
        (
            "other-client-001",
            "98765",
            ClientId::from("OTHER"),
            test_strategy_id(),
        ),
        (
            "external-strategy-001",
            "98766",
            *BINANCE_CLIENT_ID,
            StrategyId::from("EXTERNAL"),
        ),
    ] {
        let id = ClientOrderId::from(id);
        let venue_id = VenueOrderId::from(venue_id);
        let foreign = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(test_trader_id())
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(id)
            .quantity(Quantity::from("1"))
            .price(Price::from("51000.0"))
            .build();
        cache
            .borrow_mut()
            .add_order(foreign.clone(), None, Some(owner), false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(&foreign, account_id))
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::accepted(
                &foreign, account_id, venue_id,
            ))
            .unwrap();
        let pending = OrderPendingCancelSpec::builder()
            .trader_id(foreign.trader_id())
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(id)
            .account_id(account_id)
            .venue_order_id(venue_id)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();
        foreign_before.push((id, cache.borrow().order_owned(&id)));
    }

    let mut command = cancel_order_command(client_order_id);
    command.instrument_id = instrument_id;
    command.venue_order_id = Some(venue_order_id);

    match operation {
        "single" => {
            let pending = OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .build();
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::PendingCancel(pending))
                .unwrap();
            client.cancel_order(command).unwrap();
        }
        "batch" => client
            .batch_cancel_orders(BatchCancelOrders::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                test_strategy_id(),
                instrument_id,
                vec![command],
                nautilus_core::UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        "all" => client
            .cancel_all_orders(CancelAllOrders::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                test_strategy_id(),
                instrument_id,
                None,
                nautilus_core::UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        _ => unreachable!(),
    }

    wait_for_command_requests(&request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| event.client_order_id() == client_order_id)
        .await;

    if late_accept {
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ))
            .unwrap();
    }

    if terminal {
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::canceled(
                &order,
                account_id,
                Some(venue_order_id),
            ))
            .unwrap();

        if operation == "all" {
            cache
                .borrow_mut()
                .update_order(&TestOrderEventStubs::canceled(
                    &control,
                    account_id,
                    Some(VenueOrderId::from("67890")),
                ))
                .unwrap();
        }
    }

    let expected_order = cache.borrow().order_owned(&client_order_id).unwrap();
    let expected_control = cache.borrow().order_owned(&control_id);

    let result = client.disconnect().await;

    assert_eq!(
        expected_order.status(),
        if terminal {
            OrderStatus::Canceled
        } else if operation == "single" && !late_accept {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Accepted
        }
    );

    if terminal {
        result.unwrap();
    } else {
        let ids = if operation == "all" {
            "[\"shutdown-cancel-001\", \"uncanceled-order-001\"]"
        } else {
            "[\"shutdown-cancel-001\"]"
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs {ids}; venue orders may remain open"
            )
        );
    }

    assert!(!client.is_connected());
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        if terminal {
            1
        } else if operation == "all" {
            3
        } else {
            2
        }
    );
    assert_eq!(
        cache.borrow().order_owned(&client_order_id),
        Some(expected_order)
    );
    assert_eq!(cache.borrow().order_owned(&control_id), expected_control);

    if operation != "all" {
        assert_eq!(expected_control, control_before);
    }

    for (id, expected) in foreign_before {
        assert_eq!(cache.borrow().order_owned(&id), expected);
    }
}

#[rstest]
#[case::unknown_open(-1007, "NEW", CommandResponse::Success)]
#[case::unknown_terminal(-1007, "CANCELED", CommandResponse::Success)]
#[case::unexpected_open(-1006, "NEW", CommandResponse::Success)]
#[case::unexpected_terminal(-1006, "CANCELED", CommandResponse::Success)]
#[case::definite_rejection(-2010, "NEW", CommandResponse::Success)]
#[case::shared_deadline(-1007, "CANCELED", CommandResponse::DelayedSuccess)]
#[tokio::test]
async fn test_shutdown_preserves_ambiguous_submit_list_during_cancel_all(
    #[case] code: i64,
    #[case] status: &'static str,
    #[case] query_response: CommandResponse,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product_type: BinanceProductType,
) {
    let (addr, requests, release) =
        start_exec_test_server_with_batch_submit_gate(code, status, query_response).await;
    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let (instrument, qty) = match product_type {
        BinanceProductType::UsdM => ("BTCUSDT-PERP.BINANCE", "0.001"),
        BinanceProductType::CoinM => ("BTCUSD_260925.BINANCE", "1"),
        _ => unreachable!(),
    };

    let instrument_id = InstrumentId::from(instrument);
    let mut orders = Vec::new();

    for (id, price) in [
        ("shutdown-submit-001", "50123.0"),
        ("shutdown-submit-002", "50137.0"),
    ] {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from(id))
            .quantity(Quantity::from(qty))
            .price(Price::from(price))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        orders.push(order);
    }

    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    for order in &orders {
        let ExecutionEvent::Order(event) = recv_until(&mut rx, |event| matches!(event,
            ExecutionEvent::Order(OrderEventAny::Submitted(event)) if event.client_order_id == order.client_order_id()
        )).await else { panic!("Expected submission") };
        cache.borrow_mut().update_order(&event).unwrap();
    }

    wait_for_command_requests(&requests, 1).await;
    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            instrument_id,
            None,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_for_command_requests(&requests, 2).await;
    release.notify_one();
    let ambiguous = matches!(code, -1006 | -1007);
    if ambiguous {
        assert_no_order_event_matching(&mut rx, |event| {
            orders
                .iter()
                .any(|order| order.client_order_id() == event.client_order_id())
        })
        .await;
    } else {
        for order in &orders {
            let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = recv_until(&mut rx, |event| matches!(event,
                ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.client_order_id == order.client_order_id()
            )).await else { panic!("Expected definitive rejection") };
            assert_eq!(
                event.reason,
                "submit-order-list-error: code=-2010, msg=mock submit error"
            );
            assert!(!event.reconciliation);
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Rejected(event))
                .unwrap();
        }
    }

    let expected_orders: Vec<_> = orders
        .iter()
        .map(|order| cache.borrow().order_owned(&order.client_order_id()))
        .collect();
    let before_disconnect = requests.load(Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    let result = client.disconnect().await;
    let elapsed = started.elapsed();
    let delayed = matches!(query_response, CommandResponse::DelayedSuccess);
    let unresolved = ambiguous && (status != "CANCELED" || delayed);

    assert_eq!(result.err().map(|e| e.to_string()), unresolved.then(||
        "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"shutdown-submit-001\", \"shutdown-submit-002\"]; venue orders may remain open".to_string()));
    assert!(!client.is_connected());
    assert_eq!(before_disconnect, 2);

    if delayed {
        // Allow task-drain time; resetting the query budget per order would take five seconds
        assert!(
            elapsed < Duration::from_secs(4),
            "Shutdown exceeds shared query budget and task drain: {elapsed:?}"
        );
        assert!(matches!(requests.load(Ordering::Relaxed), 3 | 4));
    } else {
        assert_eq!(
            requests.load(Ordering::Relaxed),
            if ambiguous { 4 } else { 2 }
        );
    }

    assert_eq!(
        orders
            .iter()
            .map(|order| cache.borrow().order_owned(&order.client_order_id()))
            .collect::<Vec<_>>(),
        expected_orders
    );
}

#[rstest]
#[tokio::test]
async fn test_shutdown_retains_explicit_external_cancel(#[values(false, true)] terminal: bool) {
    let client_order_id = ClientOrderId::from("shutdown-external-001");
    let venue_order_id = VenueOrderId::from("22542179");

    let (addr, request_count) = start_exec_test_server_with_command_responses(CommandResponses {
        batch_cancel: CommandResponse::AmbiguousFailure,
        actual_order_client_id: Some("shutdown-external-001"),
        actual_order_status: if terminal { "CANCELED" } else { "NEW" },
        ..Default::default()
    })
    .await;

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(StrategyId::from("EXTERNAL"))
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.001"))
        .price(Price::from("50123.00"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let OrderEventAny::Accepted(mut accepted) =
        TestOrderEventStubs::accepted(&order, account_id, venue_order_id)
    else {
        unreachable!()
    };

    accepted.reconciliation = true;
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();
    let expected_order = cache.borrow().order_owned(&client_order_id);

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            Some(OrderSide::Buy),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_for_command_requests(&request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| event.client_order_id() == client_order_id)
        .await;
    let result = client.disconnect().await;
    if terminal {
        result.unwrap();
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"shutdown-external-001\"]; venue orders may remain open"
        );
    }

    assert!(!client.is_connected());
    assert_eq!(request_count.load(Ordering::Relaxed), 2);
    assert_eq!(cache.borrow().order_owned(&client_order_id), expected_order);
}

#[rstest]
#[tokio::test]
async fn test_shutdown_reports_ambiguous_ws_cancel_until_terminal_evidence(
    #[values(false, true)] terminal: bool,
) {
    let client_order_id = ClientOrderId::from("shutdown-ws-001");
    let venue_order_id = VenueOrderId::from("22542179");

    let (addr, captured) = start_exec_test_server_with_ws_trading_capture_and_hedge_mode(
        false,
        CommandResponses {
            cancel: CommandResponse::VenueReject {
                code: -1007,
                msg: "Execution status unknown",
            },
            actual_order_client_id: Some("shutdown-ws-001"),
            actual_order_status: if terminal { "CANCELED" } else { "NEW" },
            ..Default::default()
        },
    )
    .await;

    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        format!("ws://{addr}/ws-fapi/v1"),
    );
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = add_limit_order_to_cache(&cache, client_order_id);
    cache
        .borrow_mut()
        .claim_order_clients(&[(client_order_id, *BINANCE_CLIENT_ID)])
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();
    let mut command = cancel_order_command(client_order_id);
    command.venue_order_id = Some(venue_order_id);
    let mut pending = OrderPendingCancelSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(client_order_id)
        .account_id(account_id)
        .venue_order_id(venue_order_id)
        .build();
    pending.causation_id = Some(command.command_id);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending))
        .unwrap();
    let expected_order = cache.borrow().order_owned(&client_order_id);

    client.cancel_order(command).unwrap();
    let message = wait_for_ws_trading_method(&captured, "order.cancel").await;
    assert_no_order_event_matching(&mut rx, |event| event.client_order_id() == client_order_id)
        .await;
    let result = client.disconnect().await;
    if terminal {
        result.unwrap();
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"shutdown-ws-001\"]; venue orders may remain open"
        );
    }

    assert!(!client.is_connected());
    assert_eq!(message["params"]["orderId"], json!(22_542_179_i64));
    assert_eq!(
        message["params"]["origClientOrderId"],
        json!(encode_broker_id(
            &client_order_id,
            BINANCE_NAUTILUS_FUTURES_BROKER_ID
        ))
    );
    assert_eq!(cache.borrow().order_owned(&client_order_id), expected_order);
}

#[rstest]
#[case::confirmed("CANCELED", CommandResponse::Success, true)]
#[case::open("NEW", CommandResponse::Success, false)]
#[case::unavailable(
    "CANCELED",
    CommandResponse::VenueReject { code: -2013, msg: "Order does not exist" },
    false
)]
#[case::deadline("CANCELED", CommandResponse::DelayedSuccess, false)]
#[tokio::test]
async fn test_shutdown_verifies_inferred_terminal_against_venue(
    #[case] status: &'static str,
    #[case] response: CommandResponse,
    #[case] confirmed: bool,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product_type: BinanceProductType,
    #[values(OrderStatus::Canceled, OrderStatus::Rejected)] inferred: OrderStatus,
    #[values(false, true)] purge: bool,
) {
    let (addr, request_count) = start_exec_test_server_with_command_responses(CommandResponses {
        cancel_all: CommandResponse::TransportFailure,
        actual_order_query: response,
        actual_order_status: status,
        actual_order_client_id: Some("shutdown-inferred-001"),
        ..Default::default()
    })
    .await;

    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let (instrument, qty) = match product_type {
        BinanceProductType::UsdM => ("BTCUSDT-PERP.BINANCE", "0.001"),
        BinanceProductType::CoinM => ("BTCUSD_260925.BINANCE", "1"),
        _ => unreachable!(),
    };

    let instrument_id = InstrumentId::from(instrument);
    let client_order_id = ClientOrderId::from("shutdown-inferred-001");
    let venue_order_id = VenueOrderId::from("22542179");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(Quantity::from(qty))
        .price(Price::from("50000.0"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();
    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            instrument_id,
            None,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_for_command_requests(&request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| event.client_order_id() == client_order_id)
        .await;

    let event = match inferred {
        OrderStatus::Canceled => {
            let OrderEventAny::Canceled(mut canceled) =
                TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id))
            else {
                panic!("Expected cancellation stub")
            };

            canceled.reconciliation = true;
            OrderEventAny::Canceled(canceled)
        }
        OrderStatus::Rejected => OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .account_id(account_id)
                .reason("NOT_FOUND_AT_VENUE".into())
                .reconciliation(true)
                .build(),
        ),
        _ => unreachable!(),
    };

    cache.borrow_mut().update_order(&event).unwrap();
    if purge {
        cache
            .borrow_mut()
            .purge_order(client_order_id, false)
            .unwrap();
    }

    let expected_order = cache.borrow().order_owned(&client_order_id);

    let result = client.disconnect().await;
    if confirmed && !purge {
        result.unwrap();
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"shutdown-inferred-001\"]; venue orders may remain open"
        );
    }

    assert!(!client.is_connected());
    assert_eq!(
        request_count.load(Ordering::Relaxed),
        if purge { 1 } else { 2 }
    );
    assert_eq!(cache.borrow().order_owned(&client_order_id), expected_order);
}

#[rstest]
#[case::usdm_algo(BinanceProductType::UsdM, "algo", true)]
#[case::usdm_algo_collision(BinanceProductType::UsdM, "algo", false)]
#[case::usdm_single(BinanceProductType::UsdM, "single", true)]
#[case::usdm_batch(BinanceProductType::UsdM, "batch", true)]
#[case::coinm_single(BinanceProductType::CoinM, "single", true)]
#[case::coinm_batch(BinanceProductType::CoinM, "batch", true)]
#[tokio::test]
async fn test_shutdown_preserves_ambiguous_cancel_after_fallback_or_other_rejection(
    #[case] product_type: BinanceProductType,
    #[case] operation: &str,
    #[case] matching_identity: bool,
    #[values(CommandResponse::TransportFailure, CommandResponse::AmbiguousFailure)]
    failure: CommandResponse,
    #[values(false, true)] terminal: bool,
) {
    let (addr, request_count) = start_exec_test_server_with_command_responses(CommandResponses {
        cancel_all: failure,
        algo_cancel: failure,
        cancel: CommandResponse::VenueReject {
            code: -2011,
            msg: "Unknown order sent",
        },
        batch_cancel: CommandResponse::BatchPerOrderReject {
            code: -2011,
            msg: "Unknown order sent",
        },
        actual_order_status: if terminal { "CANCELED" } else { "NEW" },
        actual_order_client_id: Some(if matching_identity {
            "O-20261104-001"
        } else {
            "unrelated-numeric-id"
        }),
        algo_order_query: operation == "algo",
        algo_order_status: (!matching_identity).then_some("NEW"),
        ..Default::default()
    })
    .await;

    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(match product_type {
        BinanceProductType::UsdM => "BTCUSDT-PERP.BINANCE",
        BinanceProductType::CoinM => "BTCUSD_260925.BINANCE",
        _ => unreachable!(),
    });

    let client_order_id = ClientOrderId::from("O-20261104-001");
    let venue_order_id = VenueOrderId::from("22542179");

    let order_type = if operation == "algo" {
        OrderType::StopMarket
    } else {
        OrderType::Limit
    };

    let order = OrderTestBuilder::new(order_type)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(Quantity::from("1"))
        .price(Price::from("50000.0"))
        .trigger_price(Price::from("51000.0"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();

    if operation != "algo" {
        client
            .cancel_all_orders(CancelAllOrders::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                test_strategy_id(),
                instrument_id,
                None,
                nautilus_core::UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_for_command_requests(&request_count, 1).await;
        assert_no_order_event_matching(&mut rx, |event| event.client_order_id() == client_order_id)
            .await;
    }

    let mut command = cancel_order_command(client_order_id);
    command.instrument_id = instrument_id;
    command.venue_order_id = Some(venue_order_id);
    let mut pending = OrderPendingCancelSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .venue_order_id(venue_order_id)
        .build();
    pending.causation_id = Some(command.command_id);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending))
        .unwrap();

    if operation == "batch" {
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                test_strategy_id(),
                instrument_id,
                vec![command],
                nautilus_core::UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else {
        client.cancel_order(command).unwrap();
    }

    wait_for_command_requests(&request_count, 2).await;

    if operation == "algo" {
        assert_no_order_event_matching(&mut rx, |event| event.client_order_id() == client_order_id)
            .await;
    } else {
        let ExecutionEvent::Order(event) = recv_until(&mut rx, |event| matches!(event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) if event.client_order_id == client_order_id
        )).await else { panic!("Expected cancellation rejection") };
        cache.borrow_mut().update_order(&event).unwrap();
    }

    let expected_order = cache.borrow().order_owned(&client_order_id).unwrap();
    let result = client.disconnect().await;
    if terminal && matching_identity {
        result.unwrap();
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"O-20261104-001\"]; venue orders may remain open"
        );
    }

    assert!(!client.is_connected());
    assert_eq!(request_count.load(Ordering::Relaxed), 3);
    assert_eq!(
        expected_order.status(),
        if operation == "algo" {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Accepted
        }
    );
    assert_eq!(
        cache.borrow().order_owned(&client_order_id),
        Some(expected_order)
    );
}

#[rstest]
#[tokio::test]
async fn test_explicit_venue_cancel_rejection_emits_cancel_rejected() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-cancel-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("Unknown order sent"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_http_local_venue_order_id_parse_failure_falls_back_to_client_order_id() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("cancel-http-local-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let cancel_cmd = CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("not-a-number")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(cancel_cmd).unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_modify_stop_trigger_is_denied_before_sending() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new("modify-stop-trigger");
    add_accepted_stop_market_order_to_cache(
        &cache,
        test_instrument_id(),
        client_order_id,
        test_strategy_id(),
        OrderSide::Sell,
        VenueOrderId::from("12345"),
    );
    let mut command = modify_order_command(client_order_id);
    command.quantity = None;
    command.price = None;
    command.trigger_price = Some(Price::from("44900.00"));
    let command_id = command.command_id;

    client.modify_order(command).unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_)))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) = event else {
        panic!("Expected ModifyDenied event, was {event:?}");
    };

    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.venue_order_id, Some(VenueOrderId::from("12345")));
    assert_eq!(event.causation_id, Some(command_id));
    assert_eq!(
        event.reason.as_str(),
        "Binance does not support modifying trigger prices in place"
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_modify_failure_does_not_emit_modify_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            modify: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-modify-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_explicit_venue_modify_rejection_emits_modify_rejected() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            modify: CommandResponse::VenueReject {
                code: -4028,
                msg: "Price or quantity not changed",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-modify-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("Price or quantity not changed"));
        }
        other => panic!("Expected ModifyRejected event, was {other:?}"),
    }
}

#[rstest]
#[case::usdm_reduce_only_rest(
    BinanceProductType::UsdM,
    OrderType::Limit,
    false,
    true,
    false,
    Some("true")
)]
#[case::usdm_reduce_only_ws(
    BinanceProductType::UsdM,
    OrderType::Limit,
    true,
    true,
    false,
    Some("true")
)]
#[case::usdm_regular_rest(BinanceProductType::UsdM, OrderType::Limit, false, false, false, None)]
#[case::usdm_regular_ws(BinanceProductType::UsdM, OrderType::Limit, true, false, false, None)]
#[case::usdm_hedge_rest(BinanceProductType::UsdM, OrderType::Limit, false, true, true, None)]
#[case::usdm_hedge_ws(BinanceProductType::UsdM, OrderType::Limit, true, true, true, None)]
#[case::coinm_reduce_only(BinanceProductType::CoinM, OrderType::Limit, false, true, false, None)]
#[case::usdm_stop_limit(
    BinanceProductType::UsdM,
    OrderType::StopLimit,
    false,
    true,
    false,
    None
)]
#[tokio::test]
async fn test_modify_order_reduce_only_wire_parameter(
    #[case] product_type: BinanceProductType,
    #[case] order_type: OrderType,
    #[case] websocket: bool,
    #[case] reduce_only: bool,
    #[case] hedge_mode: bool,
    #[case] expected: Option<&str>,
) {
    let captured_queries = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let captured_ws_messages = Arc::new(parking_lot::Mutex::new(Vec::new()));

    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: Some(captured_queries.clone()),
        captured_ws_trading_messages: Some(captured_ws_messages.clone()),
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode,
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (mut client, _rx, cache) = if websocket {
        create_test_execution_client_with_ws_trading(
            format!("http://{addr}"),
            format!("ws://{addr}/ws"),
            format!("ws://{addr}/ws-fapi/v1"),
        )
    } else {
        create_test_execution_client_for_product(
            format!("http://{addr}"),
            format!("ws://{addr}/ws"),
            product_type,
        )
    };

    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let coinm = product_type == BinanceProductType::CoinM;
    let instrument_id = if coinm {
        InstrumentId::from("BTCUSD_260925.BINANCE")
    } else {
        test_instrument_id()
    };

    let client_order_id = ClientOrderId::new("modify-reduce-only");
    let order = OrderTestBuilder::new(order_type)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(if coinm { "2" } else { "0.003" }))
        .price(Price::from("50000.00"))
        .trigger_price(Price::from("49000.00"))
        .trigger_type(TriggerType::MarkPrice)
        .reduce_only(reduce_only)
        .build();
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    let mut command = modify_order_command(client_order_id);
    command.instrument_id = instrument_id;
    command.quantity = Some(Quantity::from(if coinm { "1" } else { "0.002" }));
    client.modify_order(command).unwrap();

    let expected_symbol = if coinm { "BTCUSD_260925" } else { "BTCUSDT" };
    let expected_client_id = encode_broker_id(&client_order_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID);

    let params = captured_modify_params(websocket, &captured_queries, &captured_ws_messages).await;

    let order_id = if websocket {
        json!(12345)
    } else {
        json!("12345")
    };

    assert_eq!(
        params.get("reduceOnly"),
        expected.map(serde_json::Value::from).as_ref()
    );
    assert_eq!(params.get("positionSide"), None);
    assert_eq!(params["symbol"], expected_symbol);
    assert_eq!(params["side"], "SELL");
    assert_eq!(params["orderId"], order_id);
    assert_eq!(params["origClientOrderId"], expected_client_id);
    assert_eq!(params["quantity"], if coinm { "1" } else { "0.002" });
    assert_eq!(params["price"], "51000.00");

    client.disconnect().await.unwrap();
    server.abort();
}

#[rstest]
#[case::accepted(true)]
#[case::rejected(false)]
#[tokio::test]
async fn test_claimed_reduce_only_modify(
    #[case] accepted: bool,
    #[values((false, json!("12345678")), (true, json!(12_345_678)))] transport: (
        bool,
        serde_json::Value,
    ),
) {
    let (websocket, expected_order_id) = transport;
    let captured_queries = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let captured_ws_messages = Arc::new(parking_lot::Mutex::new(Vec::new()));

    let modify = if accepted {
        CommandResponse::Success
    } else {
        CommandResponse::VenueReject {
            code: -5047,
            msg: "The original order is not a reduce-only order",
        }
    };

    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses {
            modify,
            ..Default::default()
        },
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: Some(captured_queries.clone()),
        captured_ws_trading_messages: Some(captured_ws_messages.clone()),
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    })
    .layer(middleware::from_fn(
        |request: Request, next: Next| async move {
            if request.method() == Method::GET && request.uri().path() == "/fapi/v1/openOrders" {
                let mut order = load_fixture("order_response.json");
                order["side"] = json!("SELL");
                order["reduceOnly"] = json!(true);
                order["origQty"] = json!("0.002");
                order["price"] = json!("5000.00");
                return json_response(&json!([order]));
            }

            next.run(request).await
        },
    ));

    let (router, injector) = with_ws_injector(router);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws-inject");

    let (mut client, mut rx, cache) = if websocket {
        create_test_execution_client_with_ws_trading(
            http_url,
            ws_url,
            format!("ws://{addr}/ws-fapi/v1"),
        )
    } else {
        create_test_execution_client(http_url, ws_url)
    };

    let account_id = AccountId::from("BINANCE-001");
    let strategy_id = test_strategy_id();
    let instrument_id = test_instrument_id();
    let client_order_id = ClientOrderId::from("testOrder123");
    let venue_order_id = VenueOrderId::from("12345678");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    assert!(mass_status.order_reports()[&venue_order_id].reduce_only);
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_external_order_claims(strategy_id, &[instrument_id].into())
        .unwrap();
    manager.reconcile_execution_mass_status(&mass_status, &engine);
    let original = cache.borrow().order_owned(&client_order_id).unwrap();
    assert_eq!(original.strategy_id(), strategy_id);
    assert_eq!(original.account_id(), Some(account_id));
    assert!(original.init_event().reconciliation);
    assert!(original.is_reduce_only());
    assert_eq!(original.status(), OrderStatus::Accepted);

    let quantity = Quantity::from("0.001");
    let price = Price::from("4900.00");
    let mut command = modify_order_command(client_order_id);
    command.venue_order_id = Some(venue_order_id);
    command.quantity = Some(quantity);
    command.price = Some(price);
    let command_id = command.command_id;
    let mut pending = OrderPendingUpdateSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .venue_order_id(venue_order_id)
        .build();
    pending.causation_id = Some(command_id);
    engine
        .borrow_mut()
        .process(&OrderEventAny::PendingUpdate(pending));
    engine
        .borrow_mut()
        .execute(TradingCommand::ModifyOrder(command));

    let params = captured_modify_params(websocket, &captured_queries, &captured_ws_messages).await;
    assert_eq!(params["orderId"], expected_order_id);
    assert_eq!(params["reduceOnly"], "true");
    assert_eq!(params["quantity"], quantity.to_string());
    assert_eq!(params["price"], price.to_string());
    assert_eq!(quantity.as_decimal() * price.as_decimal(), dec!(4.90));
    assert_eq!(
        cache
            .borrow()
            .instrument(&instrument_id)
            .unwrap()
            .min_notional(),
        Some(Money::from("5 USDT")),
    );

    if !accepted {
        let event = recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(order_event) if order_event.client_order_id() == client_order_id
            )
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        assert_claimed_modify_rejected(&event, &original, command_id, websocket);
        engine.borrow_mut().process(&event);

        let rejected_order = cache.borrow().order_owned(&client_order_id).unwrap();
        assert_eq!(rejected_order.status(), original.status());
        assert_eq!(rejected_order.quantity(), original.quantity());
        assert_eq!(rejected_order.price(), original.price());
        assert_eq!(rejected_order.is_reduce_only(), original.is_reduce_only());
        assert_no_order_event_matching(&mut rx, |event| {
            matches!(event, OrderEventAny::Updated(updated) if updated.client_order_id == client_order_id)
        })
        .await;
    } else if !websocket {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_)))
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        engine.borrow_mut().process(&event);
    }

    let (expected_qty, expected_price) = if accepted {
        (quantity, price)
    } else {
        (original.quantity(), original.price().unwrap())
    };

    let mut update: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    let update_time = original.ts_last().as_u64() / 1_000_000 + 1;
    update["E"] = json!(update_time);
    update["T"] = json!(update_time);
    update["o"]["c"] = json!(client_order_id.to_string());
    update["o"]["S"] = json!("SELL");
    update["o"]["o"] = json!("LIMIT");
    update["o"]["ot"] = json!("LIMIT");
    update["o"]["sp"] = json!("0");
    update["o"]["ps"] = json!("BOTH");
    update["o"]["R"] = json!(true);
    update["o"]["x"] = json!(if accepted { "AMENDMENT" } else { "NEW" });
    update["o"]["i"] = json!(12_345_678);
    update["o"]["q"] = json!(expected_qty.to_string());
    update["o"]["p"] = json!(expected_price.to_string());
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;
    injector.send(update.to_string()).unwrap();

    let observed = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await;

    let ExecutionEvent::Report(report) = observed else {
        unreachable!()
    };

    manager.reconcile_execution_report(&report, &engine);

    let final_order = cache.borrow().order_owned(&client_order_id).unwrap();
    assert_eq!(final_order.status(), OrderStatus::Accepted);
    assert_eq!(final_order.quantity(), expected_qty);
    assert_eq!(final_order.price(), Some(expected_price));
    assert!(final_order.is_reduce_only());

    if accepted {
        assert_claimed_modify_updated(
            final_order.last_event(),
            &original,
            expected_qty,
            expected_price,
            websocket,
        );
    }

    server.abort();
}

fn assert_claimed_modify_rejected(
    event: &OrderEventAny,
    original: &OrderAny,
    command_id: nautilus_core::UUID4,
    websocket: bool,
) {
    let OrderEventAny::ModifyRejected(rejected) = event else {
        panic!("Expected claimed order rejection, was {event:?}");
    };

    let reason = if websocket {
        "code=-5047: The original order is not a reduce-only order"
    } else {
        "modify-order-error: Binance error -5047 (HTTP 400): The original order is not a reduce-only order"
    };

    assert_claimed_order_identity(event, original);
    assert_eq!(rejected.causation_id, Some(command_id));
    assert!(!rejected.reconciliation);
    assert_eq!(rejected.reason, reason);
}

fn assert_claimed_modify_updated(
    event: &OrderEventAny,
    original: &OrderAny,
    quantity: Quantity,
    price: Price,
    reconciliation: bool,
) {
    let OrderEventAny::Updated(updated) = event else {
        panic!("Expected claimed order update, was {event:?}");
    };

    assert_claimed_order_identity(event, original);
    assert_eq!(updated.quantity, quantity);
    assert_eq!(updated.price, Some(price));
    assert_eq!(updated.reconciliation, reconciliation);
}

fn assert_claimed_order_identity(event: &OrderEventAny, order: &OrderAny) {
    assert_eq!(event.trader_id(), order.trader_id());
    assert_eq!(event.client_order_id(), order.client_order_id());
    assert_eq!(event.strategy_id(), order.strategy_id());
    assert_eq!(event.instrument_id(), order.instrument_id());
    assert_eq!(event.account_id(), order.account_id());
    assert_eq!(event.venue_order_id(), order.venue_order_id());
}

#[rstest]
#[tokio::test]
async fn test_whole_batch_cancel_failure_does_not_emit_per_order_cancel_rejected() {
    let (client, mut rx, _cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let first_client_order_id = ClientOrderId::new("batch-cancel-fail-test-001");
    let second_client_order_id = ClientOrderId::new("batch-cancel-fail-test-002");

    client
        .batch_cancel_orders(batch_cancel_order_command(vec![
            first_client_order_id,
            second_client_order_id,
        ]))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_per_order_batch_cancel_rejection_emits_cancel_rejected() {
    let (client, mut rx, _cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: CommandResponse::BatchPerOrderReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("batch-cancel-reject-test-001");

    client
        .batch_cancel_orders(batch_cancel_order_command(vec![client_order_id]))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("code=-2011"));
            assert!(event.reason.contains("Unknown order sent"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[case::definite(-2011, false)]
#[case::unexpected_response(-1006, true)]
#[case::status_unknown(-1007, true)]
#[tokio::test]
async fn test_batch_cancel_failure_preserves_owning_strategies(
    #[case] code: i64,
    #[case] ambiguous: bool,
) {
    let (client, mut rx, _cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: CommandResponse::BatchPerOrderReject {
                code,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    while rx.try_recv().is_ok() {}

    let cancels = ["S-001", "S-002"]
        .into_iter()
        .enumerate()
        .map(|(index, owner)| {
            CancelOrder::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from(owner),
                test_instrument_id(),
                ClientOrderId::from(format!("O-FUT-BATCH-{index}")),
                Some(VenueOrderId::from(format!("{}", 3000 + index))),
                nautilus_core::UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect::<Vec<_>>();

    client
        .batch_cancel_orders(batch_cancel_order_command_from_cancels(cancels.clone()))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    if ambiguous {
        assert_no_order_event_matching(&mut rx, |event| {
            cancels
                .iter()
                .any(|cancel| cancel.client_order_id == event.client_order_id())
        })
        .await;

        assert_eq!(request_count.load(Ordering::Relaxed), 1);
        return;
    }

    let mut actual = Vec::new();

    for _ in &cancels {
        match recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                actual.push((rejected.client_order_id, rejected.strategy_id));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    let mut expected = cancels
        .iter()
        .map(|cancel| (cancel.client_order_id, cancel.strategy_id))
        .collect::<Vec<_>>();

    actual.sort();
    expected.sort();

    assert_eq!(actual, expected);
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[case::buy(Some(OrderSide::Buy), vec![0, 2])]
#[case::sell(Some(OrderSide::Sell), vec![1, 3])]
#[tokio::test]
async fn test_sided_cancel_all_routes_matching_side_through_batch(
    #[case] order_side: Option<OrderSide>,
    #[case] expected_indices: Vec<usize>,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: CommandResponse::BatchPerOrderReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = test_instrument_id();
    let other_instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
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
        orders.push(add_accepted_limit_order_to_cache(
            &cache,
            instrument,
            ClientOrderId::from(format!("O-FUT-SIDED-{index}")),
            StrategyId::from(owner),
            side,
            VenueOrderId::from(format!("{}", 4000 + index)),
            open,
        ));
    }

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            order_side,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    let mut actual = Vec::new();

    for _ in &expected_indices {
        match recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                actual.push((rejected.client_order_id, rejected.strategy_id));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    let mut expected = expected_indices
        .iter()
        .map(|&index| {
            let (client_order_id, strategy_id) = &orders[index];
            (*client_order_id, *strategy_id)
        })
        .collect::<Vec<_>>();

    actual.sort();
    expected.sort();

    assert_eq!(actual, expected);
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_sided_cancel_all_routes_algo_orders_individually() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            batch_cancel: CommandResponse::BatchPerOrderReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            algo_cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown algo order sent",
            },
            cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        },
        ReportFixtureMode::Empty,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = test_instrument_id();

    // Opposite-side algo must be ignored
    let algo_buy_owner_a = ClientOrderId::from("O-FUT-ALGO-A");
    let algo_buy_owner_b = ClientOrderId::from("O-FUT-ALGO-B");
    let regular_buy = ClientOrderId::from("O-FUT-REGULAR");

    add_accepted_stop_market_order_to_cache(
        &cache,
        instrument_id,
        algo_buy_owner_a,
        StrategyId::from("S-001"),
        OrderSide::Buy,
        VenueOrderId::from("5000"),
    );
    add_accepted_stop_market_order_to_cache(
        &cache,
        instrument_id,
        algo_buy_owner_b,
        StrategyId::from("S-002"),
        OrderSide::Buy,
        VenueOrderId::from("5001"),
    );
    add_accepted_limit_order_to_cache(
        &cache,
        instrument_id,
        regular_buy,
        StrategyId::from("S-002"),
        OrderSide::Buy,
        VenueOrderId::from("5002"),
        true,
    );
    add_accepted_stop_market_order_to_cache(
        &cache,
        instrument_id,
        ClientOrderId::from("O-FUT-ALGO-IGNORED"),
        StrategyId::from("S-001"),
        OrderSide::Sell,
        VenueOrderId::from("5003"),
    );

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    // Batch only covers regular orders, so the single regular order goes
    // through batch while each algo order is canceled individually.
    let batch = wait_for_query(&captured_queries, "batchOrders").await;
    let order_ids = batch
        .query
        .get("orderIdList")
        .and_then(|value| serde_json::from_str::<Vec<i64>>(value).ok())
        .unwrap_or_default();
    assert_eq!(order_ids, vec![5002]);

    let algo_cancels = wait_for_queries(&captured_queries, "algoOrderCancel", 2).await;
    let mut actual_algo_ids = algo_cancels
        .iter()
        .filter_map(|entry| entry.query.get("clientAlgoId").cloned())
        .collect::<Vec<_>>();
    actual_algo_ids.sort();

    let mut expected_algo_ids = [algo_buy_owner_a, algo_buy_owner_b]
        .iter()
        .map(|client_order_id| {
            encode_broker_id(client_order_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID)
        })
        .collect::<Vec<_>>();
    expected_algo_ids.sort();

    assert_eq!(actual_algo_ids, expected_algo_ids);

    let mut actual = Vec::new();

    for _ in 0..3 {
        match recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                actual.push((rejected.client_order_id, rejected.strategy_id));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    let mut expected = [
        (algo_buy_owner_a, StrategyId::from("S-001")),
        (algo_buy_owner_b, StrategyId::from("S-002")),
        (regular_buy, StrategyId::from("S-002")),
    ]
    .to_vec();

    actual.sort();
    expected.sort();

    assert_eq!(actual, expected);
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[case::regular_buy(OrderType::Limit, OrderSide::Buy)]
#[case::regular_sell(OrderType::Limit, OrderSide::Sell)]
#[case::algo_buy(OrderType::StopMarket, OrderSide::Buy)]
#[case::algo_sell(OrderType::StopMarket, OrderSide::Sell)]
#[tokio::test]
async fn test_sided_cancel_all_scopes_requests_and_events_to_account(
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            batch_cancel: CommandResponse::BatchPerOrderReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            algo_cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown algo order sent",
            },
            cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        },
        ReportFixtureMode::Empty,
    )
    .await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    let foreign_account_id = AccountId::from("BINANCE-002");
    add_test_account_to_cache(&cache, account_id);
    add_test_account_to_cache(&cache, foreign_account_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let mut expected_events = Vec::new();
    let mut expected_order_ids = Vec::new();
    let mut expected_algo_ids = Vec::new();

    for (index, (account, owner, client_id)) in [
        (account_id, "S-001", Some(*BINANCE_CLIENT_ID)),
        (account_id, "S-002", Some(*BINANCE_CLIENT_ID)),
        (account_id, "EXTERNAL", None),
        (account_id, "RECOVERED-001", None),
        (account_id, "S-003", Some("BINANCE-OTHER".into())),
        (foreign_account_id, "S-001", Some("BINANCE-FOREIGN".into())),
        (foreign_account_id, "EXTERNAL", None),
    ]
    .into_iter()
    .enumerate()
    {
        let order = OrderTestBuilder::new(order_type)
            .trader_id(test_trader_id())
            .strategy_id(StrategyId::from(owner))
            .instrument_id(test_instrument_id())
            .client_order_id(ClientOrderId::from(format!("O-FUT-ACCOUNT-{index}")))
            .side(side)
            .quantity(Quantity::from("0.001"))
            .price(Price::from("50000.00"))
            .trigger_price(Price::from("45000.00"))
            .build();
        let order_id = 6000 + i64::try_from(index).unwrap();
        let venue_order_id = VenueOrderId::from(order_id.to_string());
        let OrderEventAny::Accepted(mut accepted) =
            TestOrderEventStubs::accepted(&order, account, venue_order_id)
        else {
            unreachable!()
        };
        // Restored venue orders may have no persisted execution-client origin
        accepted.reconciliation = client_id.is_none();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, client_id, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();

        if account == account_id {
            expected_events.push((order.client_order_id(), order.strategy_id(), Some(account)));
            expected_order_ids.push(order_id);
            expected_algo_ids.push(encode_broker_id(
                &order.client_order_id(),
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            ));
        }
    }

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            test_instrument_id(),
            Some(side),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let mut actual_events = Vec::new();

    for _ in &expected_events {
        let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) =
            recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await
        else {
            unreachable!()
        };
        actual_events.push((
            rejected.client_order_id,
            rejected.strategy_id,
            rejected.account_id,
        ));
    }

    actual_events.sort();
    expected_events.sort();
    assert_eq!(actual_events, expected_events);
    assert_no_order_event_matching(&mut rx, |_| true).await;

    let queries = captured_queries.lock().clone();
    let batches: Vec<_> = queries
        .iter()
        .filter(|entry| entry.path == "batchOrders")
        .collect();
    let mut algo_ids: Vec<_> = queries
        .iter()
        .filter(|entry| entry.path == "algoOrderCancel")
        .map(|entry| entry.query["clientAlgoId"].clone())
        .collect();
    let regular_cancels: Vec<_> = queries
        .iter()
        .filter(|entry| entry.path == "orderCancel")
        .collect();

    if order_type == OrderType::Limit {
        assert_eq!(batches.len(), 1);
        let mut order_ids: Vec<i64> =
            serde_json::from_str(&batches[0].query["orderIdList"]).unwrap();
        order_ids.sort_unstable();
        assert_eq!(order_ids, expected_order_ids);
        assert!(algo_ids.is_empty());
        assert!(regular_cancels.is_empty());
    } else {
        assert!(batches.is_empty());
        algo_ids.sort();
        expected_algo_ids.sort();
        assert_eq!(algo_ids, expected_algo_ids);
        let mut fallback_ids: Vec<_> = regular_cancels
            .iter()
            .map(|entry| entry.query["origClientOrderId"].clone())
            .collect();
        fallback_ids.sort();
        assert_eq!(fallback_ids, expected_algo_ids);
        assert!(
            regular_cancels
                .iter()
                .all(|entry| !entry.query.contains_key("orderId"))
        );
    }

    assert_eq!(
        client.disconnect().await.unwrap_err().to_string(),
        "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"O-FUT-ACCOUNT-0\", \"O-FUT-ACCOUNT-1\", \"O-FUT-ACCOUNT-2\", \"O-FUT-ACCOUNT-3\", \"O-FUT-ACCOUNT-4\"]; venue orders may remain open"
    );
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_sided_cancel_all_with_empty_cache_sends_nothing() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    while rx.try_recv().is_ok() {}

    let instrument_id = test_instrument_id();
    assert!(
        cache
            .borrow()
            .orders_open(None, Some(&instrument_id), None, None, None)
            .is_empty()
    );

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
    assert!(rx.try_recv().is_err());
}

fn add_accepted_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
    side: OrderSide,
    venue_order_id: VenueOrderId,
    open: bool,
) -> (ClientOrderId, StrategyId) {
    let order = LimitOrder::new(
        test_trader_id(),
        strategy_id,
        instrument_id,
        client_order_id,
        side,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    accept_cached_order(cache, &OrderAny::Limit(order), venue_order_id, open);

    (client_order_id, strategy_id)
}

fn add_accepted_stop_market_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
    side: OrderSide,
    venue_order_id: VenueOrderId,
) {
    let order = StopMarketOrder::new(
        test_trader_id(),
        strategy_id,
        instrument_id,
        client_order_id,
        side,
        Quantity::from("0.001"),
        Price::from("45000.00"),
        TriggerType::MarkPrice,
        TimeInForce::Gtc,
        None,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    accept_cached_order(cache, &OrderAny::StopMarket(order), venue_order_id, true);
}

fn accept_cached_order(
    cache: &Rc<RefCell<Cache>>,
    order_any: &OrderAny,
    venue_order_id: VenueOrderId,
    open: bool,
) {
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let account_id = AccountId::from("BINANCE-001");
    let accepted = TestOrderEventStubs::accepted(order_any, account_id, venue_order_id);
    let order_any = cache.borrow_mut().update_order(&accepted).unwrap();

    if !open {
        let canceled = TestOrderEventStubs::canceled(&order_any, account_id, Some(venue_order_id));
        cache.borrow_mut().update_order(&canceled).unwrap();
    }
}

#[rstest]
#[tokio::test]
async fn test_query_order_uses_binance_symbol_for_futures_symbol() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let cmd = QueryOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        ClientOrderId::new("query-symbol-test-001"),
        Some(VenueOrderId::from("12345")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.query_order(cmd).unwrap();

    let captured = wait_for_query(&captured_queries, "order").await;
    assert_query_symbol(&captured.query);
}

#[rstest]
#[tokio::test]
async fn test_delivery_order_routing_uses_raw_binance_symbol() {
    let (addr, captured_query) = start_exec_test_server_with_order_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let instrument_id = InstrumentId::from("BTCUSDT_260925.BINANCE");

    client.start().unwrap();
    client.connect().await.unwrap();

    let order = add_limit_order_for_instrument_to_cache(
        &cache,
        instrument_id,
        ClientOrderId::new("delivery-order-routing-test-001"),
    );
    client.submit_order(submit_order_command(&order)).unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();
            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_query_symbol_eq(&query, "BTCUSDT_260925", "BTCUSDT_260925.BINANCE");
}

#[rstest]
#[tokio::test]
async fn test_delivery_reports_use_raw_binance_symbol() {
    let instrument_id = InstrumentId::from("BTCUSDT_260925.BINANCE");
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            instrument_id,
            ClientOrderId::new("delivery-query-routing-test-001"),
            Some(VenueOrderId::from("12345")),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    let query = wait_for_query(&captured_queries, "order").await;

    client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(VenueOrderId::from("12345")),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let fills = wait_for_query(&captured_queries, "userTrades").await;

    client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let positions = wait_for_query(&captured_queries, "positionRisk").await;

    for captured in [&query, &fills, &positions] {
        assert_query_symbol_eq(&captured.query, "BTCUSDT_260925", "BTCUSDT_260925.BINANCE");
    }
}

#[rstest]
#[tokio::test]
async fn test_delivery_reconciliation_emits_open_order_and_position_reports() {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Delivery,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let instrument_id = InstrumentId::from("BTCUSDT_260925.BINANCE");

    client.start().unwrap();
    client.connect().await.unwrap();

    let orders = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            true,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let positions = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    assert!(
        orders
            .iter()
            .any(|report| report.instrument_id == instrument_id)
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].instrument_id, instrument_id);
}

#[rstest]
#[case::explicitly_out_of_scope(false, Some(vec!["XAUUSDT-PERP.BINANCE"]), false)]
#[case::no_explicit_ids(false, None, true)]
#[case::load_all_ignores_ids(true, Some(vec!["XAUUSDT-PERP.BINANCE"]), false)]
#[tokio::test]
async fn test_open_reconciliation_applies_only_explicit_load_id_scope(
    #[case] load_all: bool,
    #[case] load_ids: Option<Vec<&str>>,
    #[case] expect_error: bool,
) {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let provider = BinanceInstrumentProviderConfig {
        load_all,
        load_ids: load_ids.map(|ids| ids.into_iter().map(str::to_string).collect()),
        ..Default::default()
    };
    let (mut client, _rx, cache) = create_test_execution_client_with_provider(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        provider,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let result = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            true,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await;

    if expect_error {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures open order has unresolved instrument BTCUSDT-PERP.BINANCE"
        );
    } else if load_all {
        assert_eq!(result.unwrap().len(), 2);
    } else {
        assert!(result.unwrap().is_empty());
    }
}

#[rstest]
#[tokio::test]
async fn test_bounded_mass_status_marks_unresolved_historical_fills_incomplete() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::FillsOnly,
    )
    .await;
    let provider = BinanceInstrumentProviderConfig {
        filters: HashMap::from([("contract_types".to_string(), json!(["CURRENT_QUARTER"]))]),
        ..Default::default()
    };
    let (mut client, _rx, cache) = create_test_execution_client_with_provider(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        provider,
    );
    let account_id = AccountId::from("BINANCE-001");
    let client_order_id = ClientOrderId::new("retained-open-order");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    add_limit_order_to_cache(&cache, client_order_id);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(OrderAccepted::new(
            test_trader_id(),
            test_strategy_id(),
            test_instrument_id(),
            client_order_id,
            VenueOrderId::from("8886774"),
            account_id,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        )))
        .unwrap();

    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "userTrades")
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_reconciliation_rejects_spot_identity_before_query() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::FillsOnly,
    )
    .await;
    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let spot_id = currency_pair_btcusdt().id;

    client.start().unwrap();
    client.connect().await.unwrap();

    let fills = client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(spot_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let orders = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            true,
            Some(spot_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap_err();

    assert!(fills.is_empty());
    assert_eq!(
        orders.to_string(),
        "Binance Futures open order request has unresolved instrument BTCUSDT.BINANCE"
    );
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "userTrades"
                && query.path != "openOrders"
                && query.path != "openAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_historical_reconciliation_skips_unresolved_instrument_before_query() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::FillsOnly,
    )
    .await;
    let provider = BinanceInstrumentProviderConfig {
        filters: HashMap::from([("contract_types".to_string(), json!(["CURRENT_QUARTER"]))]),
        ..Default::default()
    };
    let (mut client, _rx, cache) = create_test_execution_client_with_provider(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        provider,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let instrument_id = test_instrument_id();

    client.start().unwrap();
    client.connect().await.unwrap();

    let order = client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(ClientOrderId::new("unresolved-order")),
            Some(VenueOrderId::from("12345")),
            None,
            None,
            None,
        ))
        .await
        .unwrap_err();
    let orders = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            false,
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    let fills = client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    assert_eq!(
        order.to_string(),
        "Binance Futures order request has unresolved instrument BTCUSDT-PERP.BINANCE",
    );
    assert!(orders.is_empty());
    assert!(fills.is_empty());
    assert!(captured_queries.lock().iter().all(|query| {
        query.path != "order" && query.path != "allOrders" && query.path != "userTrades"
    }));
}

#[rstest]
#[tokio::test]
async fn test_position_reconciliation_rejects_unresolved_instrument_before_query() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let provider = BinanceInstrumentProviderConfig {
        filters: HashMap::from([("contract_types".to_string(), json!(["CURRENT_QUARTER"]))]),
        ..Default::default()
    };
    let (mut client, _rx, cache) = create_test_execution_client_with_provider(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        provider,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let instrument_id = test_instrument_id();

    client.start().unwrap();
    client.connect().await.unwrap();

    let error = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Binance Futures position request has unresolved instrument BTCUSDT-PERP.BINANCE"
    );
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "positionRisk")
    );
}

#[rstest]
#[tokio::test]
async fn test_historical_algo_report_bypasses_regular_order_id_collision(
    #[values(false, true)] task_path: bool,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let venue_order_id = VenueOrderId::from("123456789");
    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        Some(venue_order_id),
        Some(algo_order_query_params()),
        None,
        None,
    );

    let result = if task_path {
        let task = client.generate_order_status_report_task(&report).unwrap();
        run_report_task(task).await
    } else {
        client.generate_order_status_report(&report).await
    }
    .unwrap()
    .unwrap();

    assert_eq!(result.venue_order_id, VenueOrderId::from("22542179"));
    assert_eq!(result.order_status, OrderStatus::Filled);
    assert_eq!(
        result.client_order_id,
        Some(ClientOrderId::from("test-algo-order-1"))
    );
    assert_eq!(result.order_type, OrderType::StopMarket);
    assert_eq!(result.trigger_price, Some(Price::from("45000.00")));
    assert_eq!(result.trigger_type, Some(TriggerType::MarkPrice));
    assert_eq!(result.filled_qty, Quantity::from("0.001"));
    assert_eq!(result.avg_px, Some(rust_decimal_macros::dec!(50000.00)));
    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;
    assert_eq!(
        algo_query.query.get("algoId").map(String::as_str),
        Some("123456789")
    );
    assert!(!algo_query.query.contains_key("clientAlgoId"));
    let history_query = wait_for_query(&captured_queries, "allAlgoOrders").await;
    assert_query_symbol(&history_query.query);
    assert_eq!(
        history_query.query.get("algoId").map(String::as_str),
        Some("123456789")
    );
    assert_eq!(
        history_query.query.get("limit").map(String::as_str),
        Some("1")
    );
    assert!(!history_query.query.contains_key("page"));
    let queries = captured_queries.lock();
    assert!(queries.iter().all(|query| {
        query.path != "order" || query.query.get("orderId").map(String::as_str) != Some("123456789")
    }));
    assert!(queries.iter().any(|query| {
        query.path == "order" && query.query.get("orderId").map(String::as_str) == Some("22542179")
    }));
}

#[rstest]
#[tokio::test]
async fn test_historical_algo_report_rejects_non_matching_history_result() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::MismatchedAlgoId,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        Some(VenueOrderId::from("123456789")),
        Some(algo_order_query_params()),
        None,
        None,
    );

    let result = client.generate_order_status_report(&report).await.unwrap();

    assert!(result.is_none());
    let history_queries = wait_for_queries(&captured_queries, "allAlgoOrders", 1).await;
    assert_eq!(history_queries.len(), 1);
    assert!(
        captured_queries
            .lock()
            .iter()
            .filter(|query| query.path == "order")
            .all(|query| query.query.get("orderId").map(String::as_str) != Some("22542179"))
    );
}

#[rstest]
#[tokio::test]
async fn test_historical_algo_report_client_id_not_found_returns_none() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::Empty,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("missing-client-id");
    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        None,
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&report).await.unwrap();

    assert!(result.is_none());
    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;
    assert!(algo_query.query.contains_key("clientAlgoId"));
    assert!(!algo_query.query.contains_key("algoId"));
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "allAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_unknown_order_id_collision_does_not_query_algo_by_venue_id() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(ClientOrderId::from("unknown-order-id")),
        Some(VenueOrderId::from("123456789")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&report).await.unwrap();

    assert!(result.is_none());
    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;
    assert!(
        algo_query
            .query
            .get("clientAlgoId")
            .is_some_and(|value| value.ends_with("unknown-order-id"))
    );
    assert!(!algo_query.query.contains_key("algoId"));
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "allAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_cached_regular_order_id_collision_skips_algo_fallback() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let client_order_id = ClientOrderId::new("regular-order-id");
    add_limit_order_to_cache(&cache, client_order_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        Some(VenueOrderId::from("123456789")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&report).await.unwrap();

    assert!(result.is_none());
    wait_for_query(&captured_queries, "order").await;
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "algoOrder" && query.path != "allAlgoOrders")
    );
}

#[rstest]
#[case::matching_size(None, "0.001")]
#[case::zero_size(Some("0"), "0.001")]
#[case::insufficient_size(Some("0.001"), "0.002")]
#[tokio::test]
async fn test_algo_report_by_client_id_enriches_from_actual_order(
    #[case] actual_order_orig_qty: Option<&'static str>,
    #[case] completed_qty: &'static str,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            actual_order_orig_qty,
            completed_qty,
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(ClientOrderId::from("test-algo-order-1")),
        None,
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&report).await;

    if actual_order_orig_qty.is_some() {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures filled quantity exceeds order quantity for 22542179"
        );
        let id = ClientOrderId::from("test-algo-order-1");
        add_recovery_stop_to_cache(&cache, id, None, Some(Quantity::from(completed_qty)));
        let cmd = position_fill_command(&client, test_instrument_id()).await;
        let result = run_report_task(client.generate_fill_reports_task(&cmd).unwrap()).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures filled quantity exceeds order quantity for 22542179"
        );
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|event| !is_order_or_report(&event)));
        return;
    }

    let result = result.unwrap().unwrap();

    assert_eq!(
        result.client_order_id,
        Some(ClientOrderId::from("test-algo-order-1"))
    );
    assert_eq!(result.order_type, OrderType::StopMarket);
    assert_eq!(result.order_status, OrderStatus::Filled);
    assert_eq!(result.venue_order_id, VenueOrderId::from("22542179"));
    assert_eq!(result.avg_px, Some(rust_decimal_macros::dec!(50000.00)));
    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;
    assert!(algo_query.query.contains_key("clientAlgoId"));
    assert!(!algo_query.query.contains_key("algoId"));
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "allAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_algo_report_by_client_id_falls_back_when_actual_order_enrichment_fails() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            actual_order_query: CommandResponse::AmbiguousFailure,
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(ClientOrderId::from("test-algo-order-1")),
        None,
        None,
        None,
        None,
    );

    let result = client
        .generate_order_status_report(&report)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        result.client_order_id,
        Some(ClientOrderId::from("test-algo-order-1"))
    );
    assert_eq!(result.order_type, OrderType::StopMarket);
    assert_eq!(result.order_status, OrderStatus::Filled);
    assert_eq!(result.venue_order_id, VenueOrderId::from("22542179"));
    assert_eq!(result.filled_qty, Quantity::from("0.001"));
    assert_eq!(result.avg_px, Some(rust_decimal_macros::dec!(50000.00)));
    let actual_query = wait_for_queries(&captured_queries, "order", 2).await;
    assert!(
        actual_query
            .iter()
            .any(|query| { query.query.get("orderId").map(String::as_str) == Some("22542179") })
    );
}

#[rstest]
#[tokio::test]
async fn test_algo_report_falls_back_when_actual_order_conversion_fails() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            invalid_actual_order: true,
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(ClientOrderId::from("test-algo-order-1")),
        None,
        None,
        None,
        None,
    );

    let result = client
        .generate_order_status_report(&report)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        result.client_order_id,
        Some(ClientOrderId::from("test-algo-order-1"))
    );
    assert_eq!(result.order_type, OrderType::StopMarket);
    assert_eq!(result.order_status, OrderStatus::Filled);
    assert_eq!(result.venue_order_id, VenueOrderId::from("22542179"));
    assert_eq!(result.filled_qty, Quantity::from("0.001"));
    assert_eq!(result.avg_px, Some(rust_decimal_macros::dec!(50000.00)));
    let actual_queries = wait_for_queries(&captured_queries, "order", 2).await;
    assert!(
        actual_queries
            .iter()
            .any(|query| query.query.get("orderId").map(String::as_str) == Some("22542179"))
    );
}

#[rstest]
#[case::matching_child("test-algo-order-1", None, true)]
#[case::regular_id_collision("other-parent", None, false)]
#[case::conflicting_side("test-algo-order-1", Some("SELL"), false)]
#[tokio::test]
async fn test_targeted_status_verifies_conditional_child(
    #[case] parent: &str,
    #[case] algo_side: Option<&'static str>,
    #[case] matches: bool,
) {
    let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            algo_side,
            actual_order_client_id: Some("venue-trigger-child"),
            actual_order_status: "FILLED",
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;

    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let id = ClientOrderId::from(parent);
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_accepted_stop_market_order_to_cache(
        &cache,
        test_instrument_id(),
        id,
        test_strategy_id(),
        OrderSide::Buy,
        child,
    );
    client.start().unwrap();
    client.connect().await.unwrap();

    let cmd = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(id),
        Some(child),
        None,
        None,
        None,
    );

    let result = run_report_task(client.generate_order_status_report_task(&cmd).unwrap()).await;
    if matches {
        let report = result.unwrap().unwrap();
        assert_eq!(report.client_order_id, Some(id));
        assert_eq!(report.venue_order_id, child);
        assert_eq!(report.order_status, OrderStatus::Filled);
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures child order does not match its conditional order"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_cached_algo_actual_order_id_uses_client_id_fallback() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            actual_order_query: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let client_order_id = ClientOrderId::new("triggered-algo-order-id");
    let actual_order_id = VenueOrderId::from("22542179");
    let cached_order = add_triggered_stop_market_order_to_cache(
        &cache,
        client_order_id,
        VenueOrderId::from("123456789"),
        actual_order_id,
    );
    assert_eq!(cached_order.venue_order_id(), Some(actual_order_id));
    client.start().unwrap();
    client.connect().await.unwrap();

    let report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        Some(actual_order_id),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&report).await.unwrap();

    assert!(result.is_none());
    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;
    assert!(
        algo_query
            .query
            .get("clientAlgoId")
            .is_some_and(|value| value.ends_with("triggered-algo-order-id"))
    );
    assert!(!algo_query.query.contains_key("algoId"));
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "allAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_bypasses_regular_order_id_collision() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let client_order_id = ClientOrderId::new("synthetic-query-client-id");
    let command = QueryOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("123456789")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(algo_order_query_params()),
        None,
        None,
    );

    client.query_order(command).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for query_order report")
        .expect("execution event channel closed");

    let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
        panic!("Expected order and covering trades, was {event:?}");
    };
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("test-algo-order-1"))
    );
    assert_eq!(report.order_type, OrderType::StopMarket);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.venue_order_id, VenueOrderId::from("22542179"));
    assert_eq!(report.filled_qty, Quantity::from("0.001"));
    assert_eq!(report.avg_px, Some(rust_decimal_macros::dec!(50000.00)));

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].venue_order_id, report.venue_order_id);
    assert_eq!(fills[0].last_qty, report.filled_qty);
    assert_eq!(fills[0].trade_id, TradeId::from("12345678"));
    assert_eq!(fills[0].commission, Money::from("0.01 USDT"));
    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;
    assert_eq!(
        algo_query.query.get("algoId").map(String::as_str),
        Some("123456789")
    );
    assert!(!algo_query.query.contains_key("clientAlgoId"));
    let history_query = wait_for_query(&captured_queries, "allAlgoOrders").await;
    assert_query_symbol(&history_query.query);
    assert_eq!(
        history_query.query.get("algoId").map(String::as_str),
        Some("123456789")
    );
    assert_eq!(
        history_query.query.get("limit").map(String::as_str),
        Some("1")
    );
    let queries = captured_queries.lock();
    assert!(queries.iter().all(|query| {
        query.path != "order" || query.query.get("orderId").map(String::as_str) != Some("123456789")
    }));
    assert!(queries.iter().any(|query| {
        query.path == "order" && query.query.get("orderId").map(String::as_str) == Some("22542179")
    }));
}

#[rstest]
#[case::missing_child(Some("22542179"), CommandResponse::VenueReject {
    code: -2013,
    msg: "Order does not exist.",
}, true)]
#[case::client_only(None, Success, true)]
#[case::child_alias(Some("022542179"), Success, true)]
#[case::missed_parent(None, Success, false)]
#[tokio::test]
async fn test_query_order_cached_algo_actual_id_uses_client_id_fallback(
    #[case] venue_id: Option<&str>,
    #[case] actual_order_query: CommandResponse,
    #[case] parent_accepted: bool,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            actual_order_query,
            ..Default::default()
        },
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");

    let (base_url_ws, injector) = if parent_accepted {
        (format!("ws://{addr}/ws"), None)
    } else {
        let (ws_addr, injector) = start_injectable_test_server().await;
        (format!("ws://{ws_addr}/ws-inject"), Some(injector))
    };

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    let account = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account);
    let client_order_id = ClientOrderId::new("triggered-query-algo-order-id");
    let actual_order_id = VenueOrderId::from("22542179");

    if parent_accepted {
        add_triggered_stop_market_order_to_cache(
            &cache,
            client_order_id,
            VenueOrderId::from("123456789"),
            actual_order_id,
        );
    } else {
        add_stream_stop_to_cache(&cache, client_order_id, account, "0.001", None);
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    if let Some(injector) = injector {
        wait_until_async(
            || async { injector.receiver_count() > 0 },
            Duration::from_secs(5),
        )
        .await;
        let mut algo = stop_algo_update(client_order_id, "0.001", false);
        algo["o"]["X"] = json!("TRIGGERED");
        algo["o"]["ai"] = json!(actual_order_id);
        injector.send(algo.to_string()).unwrap();
        apply_stop_update(&cache, &mut rx, actual_order_id, "0.001").await;
    }

    let command = QueryOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        venue_id.map(VenueOrderId::from),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.query_order(command).unwrap();
    let query = wait_for_query(&captured_queries, "order").await;
    assert_eq!(
        query.query.get("orderId").map(String::as_str),
        Some("22542179")
    );

    if matches!(actual_order_query, Success) {
        let event = recv_until(&mut rx, is_order_or_report).await;

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
            panic!("Expected child and trades, was {event:?}");
        };

        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, actual_order_id);
        assert_eq!(report.filled_qty, Quantity::from("0.001"));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].venue_order_id, actual_order_id);
        assert_eq!(fills[0].trade_id, TradeId::from("12345678"));
        assert!(
            captured_queries
                .lock()
                .iter()
                .all(|query| query.path != "algoOrder")
        );
        return;
    }

    let algo_query = wait_for_query(&captured_queries, "algoOrder").await;

    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    assert!(
        algo_query
            .query
            .get("clientAlgoId")
            .is_some_and(|value| value.ends_with("triggered-query-algo-order-id"))
    );
    assert!(!algo_query.query.contains_key("algoId"));
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "allAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_cached_regular_id_collision_skips_algo_fallback() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    let client_order_id = ClientOrderId::new("regular-query-order-id");
    add_limit_order_to_cache(&cache, client_order_id);
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let command = QueryOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("123456789")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.query_order(command).unwrap();
    wait_for_query(&captured_queries, "order").await;

    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "algoOrder" && query.path != "allAlgoOrders")
    );
}

#[rstest]
#[tokio::test]
async fn test_report_generation_uses_binance_symbol_for_futures_symbol() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = test_instrument_id();
    let order_report = GenerateOrderStatusReport::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        Some(ClientOrderId::new("order-report-symbol-test-001")),
        Some(VenueOrderId::from("12345")),
        None,
        None,
        None,
    );

    client
        .generate_order_status_report(&order_report)
        .await
        .unwrap();
    assert_query_symbol(&wait_for_query(&captured_queries, "order").await.query);

    let open_orders = GenerateOrderStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        true,
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    client
        .generate_order_status_reports(&open_orders)
        .await
        .unwrap();
    assert_query_symbol(&wait_for_query(&captured_queries, "openOrders").await.query);
    assert_query_symbol(
        &wait_for_query(&captured_queries, "openAlgoOrders")
            .await
            .query,
    );

    let all_orders = GenerateOrderStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        false,
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    let task = client
        .generate_order_status_reports_task(&all_orders)
        .unwrap();
    let reports = run_report_task(task).await.unwrap();
    assert_eq!(reports, Vec::new());
    assert_query_symbol(&wait_for_query(&captured_queries, "allOrders").await.query);

    let fills = GenerateFillReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        Some(VenueOrderId::from("12345")),
        None,
        None,
        None,
        None,
        None,
    );

    client.generate_fill_reports(fills).await.unwrap();
    assert_query_symbol(&wait_for_query(&captured_queries, "userTrades").await.query);

    let positions = GeneratePositionStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();
    assert_query_symbol(
        &wait_for_query(&captured_queries, "positionRisk")
            .await
            .query,
    );
}

#[rstest]
#[case(ReportFixtureMode::Populated, false)]
#[case(ReportFixtureMode::FillsOnly, true)]
#[tokio::test]
async fn test_generate_mass_status_includes_stable_fill_identity(
    #[case] report_fixture_mode: ReportFixtureMode,
    #[case] add_retained_order: bool,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        report_fixture_mode,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);

    if add_retained_order {
        let client_order_id = ClientOrderId::new("retained-open-order");
        add_limit_order_to_cache(&cache, client_order_id);
        let accepted = OrderAccepted::new(
            test_trader_id(),
            test_strategy_id(),
            test_instrument_id(),
            client_order_id,
            VenueOrderId::from("8886774"),
            account_id,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        );
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();

        let spot_instrument = currency_pair_btcusdt();
        let spot_instrument_id = spot_instrument.id;
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(spot_instrument))
            .unwrap();
        let spot_client_order_id = ClientOrderId::new("retained-spot-order");
        add_limit_order_for_instrument_to_cache(&cache, spot_instrument_id, spot_client_order_id);

        let spot_accepted = OrderAccepted::new(
            test_trader_id(),
            test_strategy_id(),
            spot_instrument_id,
            spot_client_order_id,
            VenueOrderId::from("8886775"),
            account_id,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        );

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(spot_accepted))
            .unwrap();
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let fill_reports: Vec<_> = mass_status.fill_reports().into_values().flatten().collect();
    let fill_query = wait_for_query(&captured_queries, "userTrades").await;

    assert_query_symbol(&fill_query.query);
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(fill_reports[0].instrument_id, test_instrument_id());
    assert_eq!(fill_reports[0].trade_id, TradeId::new("12345678"));
    assert_eq!(
        captured_queries
            .lock()
            .iter()
            .filter(|query| query.path == "userTrades")
            .count(),
        1
    );
}

#[rstest]
#[tokio::test]
async fn test_position_fill_rejects_algo_parent_collision(#[values(false, true)] submitted: bool) {
    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Completed,
    )
    .await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    let client_order_id = ClientOrderId::from(SEED_CLIENT_ORDER_ID);
    let venue_order_id = VenueOrderId::from("8886774");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    add_recovery_stop_to_cache(
        &cache,
        ClientOrderId::from("test-algo-order-1"),
        Some(venue_order_id),
        None,
    );

    if submitted {
        let order = add_limit_order_to_cache(&cache, client_order_id);
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
    }

    let command = position_fill_command(&client, test_instrument_id()).await;
    queries.lock().clear();

    while rx.try_recv().is_ok() {}

    let result = run_report_task(client.generate_fill_reports_task(&command).unwrap()).await;

    let expected = if submitted {
        format!(
            "Binance Futures fill conflicts with the cached venue order ID for {client_order_id}"
        )
    } else {
        "Binance Futures fill may belong to an unresolved submitted order".to_string()
    };

    assert_eq!(result.unwrap_err().to_string(), expected);
    assert_eq!(
        queries.lock().iter().any(|request| request.path == "order"
            && request
                .query
                .get("origClientOrderId")
                .is_some_and(|id| id.ends_with(SEED_CLIENT_ORDER_ID))),
        submitted
    );
    assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|event| is_order_or_report(&event)));
    assert_eq!(
        cache.borrow().client_order_id(&venue_order_id),
        Some(&ClientOrderId::from("test-algo-order-1"))
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_recovers_submitted_order_with_venue_fill(
    #[values(false, true)] fill_first: bool,
    #[values(OrderType::Limit, OrderType::StopMarket)] order_type: OrderType,
) {
    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Completed,
    )
    .await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    let client_order_id = ClientOrderId::from(SEED_CLIENT_ORDER_ID);
    let venue_order_id = VenueOrderId::from("8886774");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();
    let command = position_fill_command(&client, test_instrument_id()).await;
    let before_submission = client.generate_fill_reports_task(&command).unwrap();

    let order = match order_type {
        OrderType::Limit => add_limit_order_to_cache(&cache, client_order_id),
        OrderType::StopMarket => {
            add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Buy, false)
        }
        _ => unreachable!(),
    };

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    cache.borrow_mut().update_order(&submitted).unwrap();

    let error = run_report_task(before_submission).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Binance Futures fill may belong to an unresolved submitted order"
    );

    queries.lock().clear();
    let task = client.generate_fill_reports_task(&command).unwrap();
    let fills = run_report_task(task).await.unwrap();
    assert!(queries.lock().iter().all(|query| query.path != "algoOrder"));
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].client_order_id, Some(client_order_id));

    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            client_order_id,
            None,
            nautilus_core::UUID4::new(),
            command.ts_init,
            None,
            None,
            None,
        ))
        .unwrap();
    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

    let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, trades)) = event else {
        panic!("Expected order and trades, was {event:?}");
    };

    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);
    let fill = ExecutionReport::Fill(Box::new(fills.into_iter().next().unwrap()));
    if fill_first {
        manager.reconcile_execution_report(&fill, &engine);
    } else {
        manager.reconcile_execution_report(&ExecutionReport::Order(report.clone()), &engine);
        let pending = cache.borrow().order_owned(&client_order_id).unwrap();
        assert_eq!(pending.status(), OrderStatus::Accepted);
        assert_eq!(pending.filled_qty(), Quantity::from("0.000"));
        assert!(pending.trade_ids().is_empty());
    }

    let bundle = ExecutionReport::OrderWithFills(report, trades);
    manager.reconcile_execution_report(&bundle, &engine);
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Filled
    );
    manager.reconcile_execution_report(&fill, &engine);

    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("0.001"));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from("0.001"));
    assert_eq!(positions[0].events.len(), 1);
    let event = &positions[0].events[0];
    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.trade_id, TradeId::from("12345678"));
    assert_eq!(event.last_px, Price::from("50000.00"));
    assert_eq!(event.commission, Some(Money::from("0.01 USDT")));
}

#[rstest]
#[case::canonical("8886774")]
#[case::numeric_alias("08886774")]
#[tokio::test]
async fn test_futures_recovers_partial_fill_outside_trade_history(#[case] query_id: &str) {
    let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            completed_qty: "0.002",
            ..Default::default()
        },
        ReportFixtureMode::Completed,
    )
    .await;

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account_id = AccountId::from("BINANCE-001");
    let client_order_id = ClientOrderId::from(SEED_CLIENT_ORDER_ID);
    let venue_order_id = VenueOrderId::from("8886774");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.002"))
        .price(Price::from("50000.00"))
        .build();
    accept_cached_order(&cache, &order, venue_order_id, true);
    let prior = OrderFilledSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(account_id)
        .trade_id(TradeId::from("12345677"))
        .order_side(OrderSide::Buy)
        .last_qty(Quantity::from("0.001"))
        .last_px(Price::from("50000.00"))
        .currency(Currency::USDT())
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(prior))
        .unwrap();
    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            client_order_id,
            Some(VenueOrderId::from(query_id)),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            None,
            None,
            None,
        ))
        .unwrap();
    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

    let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, trades)) = event else {
        panic!("Expected order and trades, was {event:?}");
    };

    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.filled_qty, Quantity::from("0.002"));
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].trade_id, TradeId::from("12345678"));
    assert_eq!(trades[0].last_qty, Quantity::from("0.001"));
}

async fn start_delayed_trade_server(
    completed_qty: &'static str,
    algo_quantity: Option<&'static str>,
    actual_order: Option<(&'static str, &'static str, bool)>,
    conflicting_trade: Option<&'static str>,
) -> (SocketAddr, WsInjector, Arc<SnapshotDelay>, CapturedQueries) {
    let queries = CapturedQueries::default();
    let delay = Arc::new(SnapshotDelay::default());
    let trades = delay.clone();

    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses {
            completed_qty,
            actual_order_orig_qty: actual_order.map(|(_, qty, _)| qty),
            actual_order_status: actual_order.map_or("FILLED", |(status, _, _)| status),
            actual_order_reduce_only: actual_order.is_some_and(|(_, _, reduce_only)| reduce_only),
            algo_quantity,
            actual_order_client_id: Some("venue-trigger-child"),
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: Some(queries.clone()),
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::DirectAlgo,
        hedge_mode: false,
    })
    .layer(middleware::from_fn(move |request: Request, next: Next| {
        let trades = trades.clone();

        async move {
            if request.uri().path().ends_with("/userTrades") {
                trades.requested.notify_one();
                trades.release.notified().await;

                if let Some(field) = conflicting_trade {
                    let now = get_atomic_clock_realtime().get_time_ns().as_millis() as i64;
                    let mut fill = snapshot_fill("BTCUSDT", 22_542_179, 12_345_678, now);
                    fill["qty"] = json!(completed_qty);
                    fill["positionSide"] = json!("BOTH");
                    let mut other = fill.clone();
                    other["id"] = json!(12_345_679);

                    if field == "side" {
                        other["side"] = json!("SELL");
                        other["buyer"] = json!(false);
                    } else if field == "position" {
                        other["positionSide"] = json!("SHORT");
                    } else if field == "split" {
                        fill["qty"] = json!("0.001");
                        other["qty"] = json!("0.001");
                    }

                    return json_response(&json!([fill, other]));
                }
            }

            next.run(request).await
        }
    }));

    let (router, injector) = with_ws_injector(router);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    (addr, injector, delay, queries)
}

fn add_stream_stop_to_cache(
    cache: &Rc<RefCell<Cache>>,
    id: ClientOrderId,
    account: AccountId,
    submitted_qty: &str,
    restored: Option<VenueOrderId>,
) {
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(submitted_qty))
        .reduce_only(true)
        .trigger_price(Price::from("45000.00"))
        .trigger_type(TriggerType::MarkPrice)
        .build();

    let initial = match restored {
        Some(parent) => TestOrderEventStubs::accepted(&order, account, parent),
        None => TestOrderEventStubs::submitted(&order, account),
    };

    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&initial).unwrap();
}

fn stop_algo_update(id: ClientOrderId, submitted_qty: &str, close_all: bool) -> serde_json::Value {
    let mut algo: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/algo_update_new.json"
    ))
    .unwrap();
    algo["o"]["caid"] = json!(id);
    algo["o"]["aid"] = json!(123_456_789);
    algo["o"]["s"] = json!("BTCUSDT");
    algo["o"]["S"] = json!("BUY");
    algo["o"]["o"] = json!("STOP_MARKET");
    algo["o"]["q"] = json!(if close_all { "0" } else { submitted_qty });
    algo["o"]["R"] = json!(true);
    algo["o"]["cp"] = json!(close_all);
    algo["o"]["tp"] = json!("45000.00");
    algo
}

fn is_order_or_report(event: &ExecutionEvent) -> bool {
    matches!(event, ExecutionEvent::Order(_) | ExecutionEvent::Report(_))
}

async fn apply_stop_acceptance(
    cache: &Rc<RefCell<Cache>>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    parent: VenueOrderId,
) {
    let ExecutionEvent::Order(accepted @ OrderEventAny::Accepted(_)) =
        recv_until(rx, is_order_or_report).await
    else {
        panic!("Expected parent acceptance");
    };

    let order = cache.borrow_mut().update_order(&accepted).unwrap();
    assert_eq!(order.venue_order_id(), Some(parent));
}

async fn apply_stop_update(
    cache: &Rc<RefCell<Cache>>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    child: VenueOrderId,
    quantity: &str,
) {
    let ExecutionEvent::Order(updated @ OrderEventAny::Updated(_)) =
        recv_until(rx, is_order_or_report).await
    else {
        panic!("Expected matching-engine ID or quantity update");
    };

    let order = cache.borrow_mut().update_order(&updated).unwrap();
    assert_eq!(order.venue_order_id(), Some(child));
    assert_eq!(order.quantity(), Quantity::from(quantity));
}

async fn position_fill_command(
    client: &dyn ExecutionClient,
    instrument_id: InstrumentId,
) -> GenerateFillReports {
    let ts = get_atomic_clock_realtime().get_time_ns();

    let positions = GeneratePositionStatusReports::new(
        nautilus_core::UUID4::new(),
        ts,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    run_report_task(
        client
            .generate_position_status_reports_task(&positions)
            .unwrap(),
    )
    .await
    .unwrap();

    GenerateFillReports::new(
        nautilus_core::UUID4::new(),
        ts,
        Some(instrument_id),
        None,
        None,
        None,
        None,
        Some(positions.command_id),
        None,
    )
}

#[rstest]
#[tokio::test]
async fn test_query_order_child_id_allows_finished_resize_before_trade() {
    let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            algo_order_status: Some("TRIGGERED"),
            algo_quantity: Some("0.005"),
            completed_qty: "0",
            actual_order_query: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;

    let (ws_addr, injector) = start_injectable_test_server().await;
    let (mut client, mut rx, cache) = create_test_execution_client(
        format!("http://{addr}"),
        format!("ws://{ws_addr}/ws-inject"),
    );
    let id = ClientOrderId::from("test-algo-order-1");
    let account = AccountId::from("BINANCE-001");
    let parent = VenueOrderId::from("123456789");
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    add_stream_stop_to_cache(&cache, id, account, "0.005", Some(parent));
    client.start().unwrap();
    client.connect().await.unwrap();
    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            id,
            Some(parent),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            Some(algo_order_query_params()),
            None,
            None,
        ))
        .unwrap();
    apply_stop_update(&cache, &mut rx, child, "0.005").await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected the triggered parent without executions");
    };

    assert_eq!(report.venue_order_id, child);
    assert_eq!(report.filled_qty, Quantity::from("0.000"));
    let mut finished = stop_algo_update(id, "0.003", false);
    finished["o"]["X"] = json!("FINISHED");
    finished["o"]["aq"] = json!("0.003");
    finished["o"]["ai"] = json!(child);
    let mut trade: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_trade.json"
    ))
    .unwrap();
    trade["o"]["c"] = json!(id);
    trade["o"]["i"] = json!(22_542_179);
    trade["o"]["X"] = json!("FILLED");
    trade["o"]["ps"] = json!("BOTH");
    trade["o"]["R"] = json!(true);

    for field in ["q", "l", "z"] {
        trade["o"][field] = json!("0.003");
    }

    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;
    injector.send(finished.to_string()).unwrap();
    injector.send(trade.to_string()).unwrap();
    apply_stop_update(&cache, &mut rx, child, "0.003").await;
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));

    let ExecutionEvent::Report(report @ ExecutionReport::Fill(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected the delayed child trade");
    };

    manager.reconcile_execution_report(&report, &engine);
    let order = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.venue_order_id(), Some(child));
    assert_eq!(order.quantity(), Quantity::from("0.003"));
    assert_eq!(order.filled_qty(), Quantity::from("0.003"));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
}

#[rstest]
#[case::stream_first(true, "TRIGGERED", false, "0.001")]
#[case::http_first(false, "TRIGGERED", false, "0.001")]
#[case::http_before_finished(false, "FINISHED", false, "0.001")]
#[case::stream_terminal(true, "TRIGGERED", true, "0.001")]
#[case::finished_without_trigger(true, "FINISHED", false, "0.001")]
#[case::finished_close_all(true, "FINISHED", false, "0.002")]
#[tokio::test]
async fn test_query_order_recovers_fills_across_stream_promotion(
    #[case] stream_first: bool,
    #[case] status: &str,
    #[case] cancel: bool,
    #[case] completed_qty: &'static str,
) {
    let close_all = completed_qty != "0.001";

    let submitted_qty = if stream_first { "0.001" } else { "0.005" };
    let (addr, injector, delay, _) = start_delayed_trade_server(
        completed_qty,
        (!close_all).then_some(submitted_qty),
        None,
        None,
    )
    .await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    let id = ClientOrderId::from("test-algo-order-1");
    let account = AccountId::from("BINANCE-001");
    let parent = VenueOrderId::from("123456789");
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    add_stream_stop_to_cache(&cache, id, account, submitted_qty, None);
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;

    let algo = stop_algo_update(id, submitted_qty, close_all);
    if stream_first {
        injector.send(algo.to_string()).unwrap();
        apply_stop_acceptance(&cache, &mut rx, parent).await;
    }

    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            id,
            stream_first.then_some(parent),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            None,
            None,
            None,
        ))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), delay.requested.notified())
        .await
        .unwrap();
    let mut update = algo.clone();
    update["o"]["X"] = json!(status);
    update["o"]["aq"] = json!(completed_qty);
    update["o"]["ai"] = json!(child);
    let mut canceled = update.clone();
    canceled["o"]["X"] = json!("CANCELED");

    if stream_first {
        injector.send(update.to_string()).unwrap();
    } else {
        delay.release.notify_one();
    }

    apply_stop_update(&cache, &mut rx, child, "0.001").await;

    if cancel {
        injector.send(canceled.to_string()).unwrap();
        assert!(matches!(
            recv_until(&mut rx, is_order_or_report).await,
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));
    }

    if stream_first {
        delay.release.notify_one();
    }

    if close_all {
        apply_stop_update(&cache, &mut rx, child, completed_qty).await;
    }

    let event = recv_until(&mut rx, is_order_or_report).await;

    let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
        panic!("Expected recovered trades immediately after promotion, was {event:?}");
    };

    assert_eq!(report.client_order_id, Some(id));
    assert_eq!(report.venue_order_id, child);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].venue_order_id, child);
    assert_eq!(fills[0].trade_id, TradeId::from("12345678"));
    assert_eq!(fills[0].last_qty, Quantity::from(completed_qty));
    assert_eq!(fills[0].last_px, Price::from("50000.00"));
    assert_eq!(fills[0].commission, Money::from("0.01 USDT"));

    if !stream_first {
        injector.send(algo.to_string()).unwrap();
        injector.send(update.to_string()).unwrap();

        if status == "FINISHED" {
            canceled["o"]["caid"] = json!("stream-marker");
            canceled["o"]["aid"] = json!(123_456_790);
            canceled["o"]["ai"] = json!("");
            injector.send(canceled.to_string()).unwrap();

            let marker = recv_until(&mut rx, is_order_or_report).await;

            let ExecutionEvent::Report(ExecutionReport::Order(marker)) = marker else {
                panic!("Unexpected update after child size recovery: {marker:?}");
            };

            assert_eq!(
                marker.client_order_id,
                Some(ClientOrderId::from("stream-marker"))
            );
            return;
        }

        injector.send(canceled.to_string()).unwrap();
        let next = recv_until(&mut rx, is_order_or_report).await;
        assert!(
            matches!(next, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
            "Unexpected late update {next:?}"
        );
    }
}

#[rstest]
#[case::unacknowledged(None, None, false)]
#[case::queued_parent(None, Some("NEW"), false)]
#[case::queued_child(None, Some("FINISHED"), false)]
#[case::pending_cancel(None, None, true)]
#[case::wrong_side(Some("side"), None, false)]
#[case::wrong_position(Some("position"), None, false)]
#[case::excess_quantity(Some("quantity"), None, false)]
#[tokio::test]
async fn test_futures_recovers_partial_stop_before_parent_acceptance(
    #[case] conflicting_trade: Option<&'static str>,
    #[case] queued: Option<&str>,
    #[case] cancel: bool,
    #[values(true, false)] use_position_ids: bool,
) {
    let (addr, injector, delay, queries) = start_delayed_trade_server(
        "0.001",
        Some("0.003"),
        Some(("EXPIRED", "0.003", false)),
        conflicting_trade,
    )
    .await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_position_ids(
        format!("http://{addr}"),
        format!("ws://{addr}/ws-inject"),
        use_position_ids,
    );
    let id = ClientOrderId::from("test-algo-order-1");
    let account = AccountId::from("BINANCE-001");
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    add_stream_stop_to_cache(&cache, id, account, "0.003", None);
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;

    let cmd = position_fill_command(&client, test_instrument_id()).await;

    let algo = stop_algo_update(id, "0.003", false);

    if cancel {
        let pending = OrderPendingCancelSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(id)
            .account_id(account)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();
    }

    let acceptance = queue_stop_acceptance(&injector, &mut rx, &algo, child, queued).await;

    delay.release.notify_one();
    let result = run_report_task(client.generate_fill_reports_task(&cmd).unwrap()).await;

    let expected = match conflicting_trade {
        Some("quantity") => {
            format!("Binance Futures trades exceed terminal executed quantity for {id}")
        }
        Some(_) => format!("Binance Futures fill conflicts with the side or position of {id}"),
        None => "Binance Futures fill awaits order reconciliation".to_string(),
    };

    assert_eq!(result.unwrap_err().to_string(), expected);

    if conflicting_trade.is_some() {
        injector.send(algo.to_string()).unwrap();
        apply_stop_acceptance(&cache, &mut rx, VenueOrderId::from("123456789")).await;
        return;
    }

    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);

    if let Some(event) = acceptance {
        manager.process_order_event(&event, &engine);
        assert_eq!(
            cache.borrow().order(&id).unwrap().venue_order_id(),
            Some(if queued == Some("NEW") {
                VenueOrderId::from("123456789")
            } else {
                child
            })
        );
    }

    let poll = || {
        delay.release.notify_one();
        let task = engine
            .borrow()
            .get_client(&BINANCE_CLIENT_ID)
            .unwrap()
            .generate_fill_reports_task(&cmd)
            .unwrap();
        run_report_task(task)
    };

    let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected child binding before acknowledgment");
    };

    manager.process_order_event(&update, &engine);
    let bound = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(bound.venue_order_id(), Some(child));

    if cancel {
        assert_eq!(bound.status(), OrderStatus::PendingCancel);
        assert!(bound.has_pending_cancel_command());
    } else {
        if queued.is_none() {
            assert_eq!(bound.status(), OrderStatus::Submitted);
        }

        if queued != Some("NEW") {
            engine
                .borrow()
                .get_client(&BINANCE_CLIENT_ID)
                .unwrap()
                .cancel_order(cancel_order_command_without_venue_id(id))
                .unwrap();
            let request = wait_for_query(&queries, "orderCancel").await;
            assert_eq!(request.query["orderId"], "22542179");
            assert!(!queries.lock().iter().any(|q| q.path == "algoOrderCancel"));
        }

        let ExecutionEvent::Report(status @ ExecutionReport::Order(_)) =
            recv_until(&mut rx, is_order_or_report).await
        else {
            panic!("Expected matching-engine order report");
        };

        manager.reconcile_execution_report(&status, &engine);
        assert_eq!(
            cache.borrow().order(&id).unwrap().status(),
            OrderStatus::Accepted
        );
    }

    let ready = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(ready.venue_order_id(), Some(child));
    assert_eq!(ready.filled_qty(), Quantity::from("0.000"));

    // The node can discard a completed collection after unrelated position activity
    let discarded = poll().await.unwrap();
    let fills = poll().await.unwrap();
    assert_eq!(discarded[0].trade_id, fills[0].trade_id);
    let [fill] = fills.try_into().expect("Expected one partial fill");
    assert_eq!(fill.client_order_id, Some(id));
    assert_eq!(fill.venue_order_id, child);
    manager.reconcile_execution_report(&ExecutionReport::Fill(Box::new(fill)), &engine);

    if queued != Some("FINISHED") {
        assert_late_stop_updates_ignored(&injector, &mut rx, algo, id).await;
    }

    if cancel {
        let pending = cache.borrow().order_owned(&id).unwrap();
        assert_eq!(pending.status(), OrderStatus::PendingCancel);
        assert_eq!(pending.filled_qty(), Quantity::from("0.001"));
        let rejected = OrderCancelRejectedSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(id)
            .venue_order_id(child)
            .account_id(account)
            .build();
        manager.process_order_event(&OrderEventAny::CancelRejected(rejected), &engine);
    }

    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.venue_order_id(), Some(child));
    assert_eq!(order.filled_qty(), Quantity::from("0.001"));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
}

async fn queue_stop_acceptance(
    injector: &WsInjector,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    algo: &serde_json::Value,
    child: VenueOrderId,
    queued: Option<&str>,
) -> Option<OrderEventAny> {
    let status = queued?;
    let mut algo = algo.clone();
    if status == "FINISHED" {
        algo["o"]["X"] = json!(status);
        algo["o"]["aq"] = json!("0.001");
        algo["o"]["ai"] = json!(child);
    }

    injector.send(algo.to_string()).unwrap();

    let ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) =
        recv_until(rx, is_order_or_report).await
    else {
        panic!("Expected queued acceptance");
    };

    Some(event)
}

async fn assert_late_stop_updates_ignored(
    injector: &WsInjector,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    mut algo: serde_json::Value,
    id: ClientOrderId,
) {
    injector.send(algo.to_string()).unwrap();
    let mut new_child: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    new_child["o"]["c"] = json!(id);
    new_child["o"]["i"] = json!(22_542_179);
    new_child["o"]["o"] = json!("MARKET");
    new_child["o"]["ot"] = json!("STOP_MARKET");
    new_child["o"]["q"] = json!("0.005");
    new_child["o"]["sp"] = json!("45000.00");
    new_child["o"]["ps"] = json!("BOTH");
    new_child["o"]["R"] = json!(true);
    injector.send(new_child.to_string()).unwrap();
    algo["o"]["caid"] = json!("stream-marker");
    algo["o"]["aid"] = json!(123_456_790);
    algo["o"]["X"] = json!("CANCELED");
    injector.send(algo.to_string()).unwrap();
    let event = recv_until(rx, is_order_or_report).await;

    let ExecutionEvent::Report(ExecutionReport::Order(marker)) = event else {
        panic!("Unexpected event after partial fill: {event:?}");
    };

    assert_eq!(
        marker.client_order_id,
        Some(ClientOrderId::from("stream-marker"))
    );
}

#[rstest]
#[case::trade("0", false)]
#[case::cancel("0.001", true)]
#[tokio::test]
async fn test_finished_stop_promotes_reconciled_parent_before_child_execution(
    #[case] executed: &str,
    #[case] canceled: bool,
    #[values(false, true)] close_all: bool,
) {
    let (addr, injector, delay, _) = start_delayed_trade_server(
        "0.001",
        Some("0.003"),
        Some(("EXPIRED", "0.003", false)),
        None,
    )
    .await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    let id = ClientOrderId::from("test-algo-order-1");
    let account = AccountId::from("BINANCE-001");
    let parent = VenueOrderId::from("123456789");
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    add_stream_stop_to_cache(&cache, id, account, "0.003", None);
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;
    let order = cache.borrow().order_owned(&id).unwrap();
    let accepted = TestOrderEventStubs::accepted(&order, account, parent);
    cache.borrow_mut().update_order(&accepted).unwrap();
    let mut algo = stop_algo_update(id, "0.003", close_all);
    algo["o"]["X"] = json!("FINISHED");
    algo["o"]["aq"] = json!(executed);
    algo["o"]["ai"] = json!(child);
    injector.send(algo.to_string()).unwrap();
    let mut trade: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_trade.json"
    ))
    .unwrap();
    trade["o"]["c"] = json!(id);
    trade["o"]["i"] = json!(22_542_179);
    trade["o"]["o"] = json!("MARKET");
    trade["o"]["ot"] = json!("STOP_MARKET");
    trade["o"]["q"] = json!("0.003");
    trade["o"]["ps"] = json!("BOTH");
    trade["o"]["R"] = json!(true);
    trade["o"]["cp"] = json!(close_all);

    if canceled {
        trade["o"]["x"] = json!("CANCELED");
        trade["o"]["X"] = json!("CANCELED");
        trade["o"]["l"] = json!("0");
        trade["o"]["t"] = json!(0);
    }

    injector.send(trade.to_string()).unwrap();
    let cmd = position_fill_command(&client, test_instrument_id()).await;
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);

    let report = loop {
        match recv_until(&mut rx, is_order_or_report).await {
            ExecutionEvent::Order(event @ OrderEventAny::Canceled(_)) if canceled => {
                manager.process_order_event(&event, &engine);
                delay.release.notify_one();
                let task = engine
                    .borrow()
                    .get_client(&BINANCE_CLIENT_ID)
                    .unwrap()
                    .generate_fill_reports_task(&cmd)
                    .unwrap();
                let [fill] = run_report_task(task)
                    .await
                    .unwrap()
                    .try_into()
                    .expect("Expected a single child trade");
                break ExecutionReport::Fill(Box::new(fill));
            }
            ExecutionEvent::Order(event) => {
                manager.process_order_event(&event, &engine);
            }
            ExecutionEvent::Report(report @ ExecutionReport::Fill(_)) if !canceled => break report,
            other => panic!("Unexpected event {other:?}"),
        }
    };

    manager.reconcile_execution_report(&report, &engine);
    let order = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(order.venue_order_id(), Some(child));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    assert_eq!(order.filled_qty(), Quantity::from("0.001"));
    assert_eq!(
        order.status(),
        if canceled {
            OrderStatus::Canceled
        } else {
            OrderStatus::PartiallyFilled
        }
    );
}

#[rstest]
#[case::restored(Some("0.001"), None, true, false, "0.001")]
#[case::reconciled(Some("0.001"), None, false, true, "0.001")]
#[case::partial(Some("0.003"), Some("0.003"), false, true, "0.001")]
#[case::close_all(None, None, false, true, "0.001")]
#[case::partial_close_all(None, Some("0.004"), false, true, "0.002")]
#[case::before_execution(Some("0.003"), Some("0.003"), false, true, "0")]
#[case::reduced(Some("0.005"), None, false, false, "0.001")]
#[case::reduced_before_execution(Some("0.005"), None, false, false, "0")]
#[tokio::test]
async fn test_position_poll_recovers_finished_stop_without_private_fill(
    #[case] algo_qty: Option<&'static str>,
    #[case] partial_qty: Option<&'static str>,
    #[case] restored: bool,
    #[case] reconciled: bool,
    #[case] executed_qty: &'static str,
) {
    let trade_qty = if executed_qty == "0" {
        "0.001"
    } else {
        executed_qty
    };

    let submitted_qty = algo_qty.unwrap_or("0.001");
    let child_qty = partial_qty.unwrap_or("0.001");
    let pending = partial_qty.is_some() || algo_qty.is_none();
    let (addr, injector, delay, queries) = start_delayed_trade_server(
        trade_qty,
        algo_qty,
        partial_qty.map(|qty| ("EXPIRED", qty, false)),
        None,
    )
    .await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    let id = ClientOrderId::from("test-algo-order-1");
    let account = AccountId::from("BINANCE-001");
    let parent = VenueOrderId::from("123456789");
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    add_stream_stop_to_cache(
        &cache,
        id,
        account,
        submitted_qty,
        restored.then_some(parent),
    );
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;

    let mut algo = stop_algo_update(id, submitted_qty, algo_qty.is_none());

    if reconciled {
        let order = cache.borrow().order_owned(&id).unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account, parent);
        cache.borrow_mut().update_order(&accepted).unwrap();
    } else if !restored {
        injector.send(algo.to_string()).unwrap();
        apply_stop_acceptance(&cache, &mut rx, parent).await;
    }

    algo["o"]["X"] = json!("FINISHED");
    algo["o"]["aq"] = json!(executed_qty);
    algo["o"]["ai"] = json!(child);
    injector.send(algo.to_string()).unwrap();

    if pending {
        let ExecutionEvent::Order(accepted @ OrderEventAny::Accepted(_)) =
            recv_until(&mut rx, is_order_or_report).await
        else {
            panic!("Expected late acceptance");
        };

        assert!(cache.borrow_mut().update_order(&accepted).is_err());
        assert_eq!(
            cache.borrow().order(&id).unwrap().venue_order_id(),
            Some(parent)
        );
    } else {
        apply_stop_update(&cache, &mut rx, child, submitted_qty).await;
    }

    let cmd = position_fill_command(&client, test_instrument_id()).await;

    if submitted_qty != child_qty || pending {
        delay.release.notify_one();
        let error = run_report_task(client.generate_fill_reports_task(&cmd).unwrap())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Binance Futures fill awaits order reconciliation"
        );

        apply_stop_update(&cache, &mut rx, child, child_qty).await;
    }

    if partial_qty.is_some() {
        client
            .cancel_order(cancel_order_command_without_venue_id(id))
            .unwrap();
        let cancel = wait_for_query(&queries, "orderCancel").await;
        assert_eq!(cancel.query["orderId"], "22542179");
        assert!(!queries.lock().iter().any(|q| q.path == "algoOrderCancel"));
    }

    delay.release.notify_one();
    let fills = run_report_task(client.generate_fill_reports_task(&cmd).unwrap())
        .await
        .unwrap();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].client_order_id, Some(id));
    assert_eq!(fills[0].venue_order_id, child);
    assert_eq!(fills[0].trade_id, TradeId::from("12345678"));
    assert_eq!(fills[0].last_qty, Quantity::from(trade_qty));
    assert_eq!(fills[0].commission, Money::from("0.01 USDT"));
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);
    let fill = ExecutionReport::Fill(Box::new(fills.into_iter().next().unwrap()));
    manager.reconcile_execution_report(&fill, &engine);
    manager.reconcile_execution_report(&fill, &engine);
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.venue_order_id(), Some(child));
    assert_eq!(order.quantity(), Quantity::from(child_qty));
    assert_eq!(order.filled_qty(), Quantity::from(trade_qty));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    assert_eq!(
        order.status(),
        if partial_qty.is_some() {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Filled
        }
    );
}

#[rstest]
#[case::parent(
    Some("123456789"),
    false,
    false,
    "venue-trigger-child",
    Some("0.001"),
    false
)]
#[case::client(None, false, false, "venue-trigger-child", Some("0.001"), false)]
#[case::child(
    Some("22542179"),
    false,
    true,
    "venue-trigger-child",
    Some("0.001"),
    false
)]
#[case::child_first(
    Some("22542179"),
    false,
    false,
    "venue-trigger-child",
    Some("0.001"),
    false
)]
#[case::position_poll(None, true, false, "venue-trigger-child", Some("0.001"), false)]
#[case::missing_actual_qty(None, true, false, "venue-trigger-child", None, false)]
#[case::zero_actual_qty(None, true, false, "venue-trigger-child", Some("0"), false)]
#[case::shared_client_id(None, true, false, "test-algo-order-1", Some("0.001"), false)]
#[case::close_query(
    Some("123456789"),
    false,
    false,
    "venue-trigger-child",
    Some("0.002"),
    false
)]
#[case::close_poll(None, true, false, "venue-trigger-child", Some("0.002"), false)]
#[case::close_bound(
    Some("22542179"),
    true,
    false,
    "venue-trigger-child",
    Some("0.002"),
    false
)]
#[case::late_parent(None, false, false, "venue-trigger-child", Some("0.001"), true)]
#[case::late_parent_regular(None, false, false, "test-algo-order-1", Some("0.001"), true)]
#[tokio::test]
async fn test_futures_recovers_triggered_order_with_matching_engine_fills(
    #[case] venue_id: Option<&str>,
    #[case] position_poll: bool,
    #[case] promoted: bool,
    #[case] child_client_id: &'static str,
    #[case] actual_qty: Option<&'static str>,
    #[case] late_parent: bool,
) {
    let completed_qty = actual_qty.filter(|qty| *qty != "0").unwrap_or("0.001");
    let close_position = completed_qty != "0.001";
    let incomplete = actual_qty != Some(completed_qty);
    let needs_child = close_position || incomplete;

    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            actual_order_client_id: Some(child_client_id),
            completed_qty,
            algo_order_status: incomplete.then_some("FINISHED"),
            algo_executed_qty: actual_qty,
            actual_order_query: match (position_poll, needs_child) {
                (true, false) => DelayedSuccess,
                _ => Success,
            },
            submit: CommandResponse::VenueReject {
                code: -2013,
                msg: "Order does not exist.",
            },
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let client_order_id = ClientOrderId::from("test-algo-order-1");
    let parent = VenueOrderId::from("123456789");
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    let child = VenueOrderId::from("22542179");
    let venue_id = venue_id.map(VenueOrderId::from);
    let initial_id = venue_id.unwrap_or(parent);

    if promoted {
        add_triggered_stop_market_order_to_cache(&cache, client_order_id, parent, child);
    } else {
        add_recovery_stop_to_cache(
            &cache,
            client_order_id,
            (!late_parent).then_some(initial_id),
            close_position.then(|| Quantity::from(completed_qty)),
        );
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    let command = position_fill_command(&client, test_instrument_id()).await;

    if position_poll {
        queries.lock().clear();
        let task = client.generate_fill_reports_task(&command).unwrap();
        let err = run_report_task(task).await.unwrap_err();
        let lookups: Vec<_> = queries
            .lock()
            .iter()
            .filter(|query| query.path == "order")
            .map(|query| query.query["orderId"].clone())
            .collect();
        assert_eq!(lookups, vec![child.to_string(); usize::from(needs_child)]);
        assert_eq!(
            err.to_string(),
            "Binance Futures fill awaits order reconciliation"
        );
        assert_eq!(
            cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .venue_order_id(),
            Some(initial_id)
        );
    } else {
        client
            .query_order(QueryOrder::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                test_strategy_id(),
                test_instrument_id(),
                client_order_id,
                venue_id,
                nautilus_core::UUID4::new(),
                command.ts_init,
                None,
                None,
                None,
            ))
            .unwrap();
    }

    if late_parent {
        let order = cache.borrow().order_owned(&client_order_id).unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&order, AccountId::from("BINANCE-001"), parent);
        cache.borrow_mut().update_order(&accepted).unwrap();
    }

    let update = if initial_id == child && !position_poll {
        None
    } else {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(_) | ExecutionEvent::Report(_))
        })
        .await;

        let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) = event else {
            panic!("Expected venue ID update before fill, was {event:?}");
        };

        Some(update)
    };

    let bundle = if position_poll {
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).all(|event| !matches!(
                event,
                ExecutionEvent::Order(_) | ExecutionEvent::Report(_)
            ))
        );

        None
    } else {
        let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, trades)) = event else {
            panic!("Expected order and trades, was {event:?}");
        };

        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, VenueOrderId::from("22542179"));
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].venue_order_id, report.venue_order_id);
        assert_eq!(trades[0].trade_id, TradeId::from("12345678"));

        Some(ExecutionReport::OrderWithFills(report, trades))
    };

    let replay = client.generate_fill_reports_task(&command).unwrap();
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);

    if let Some(update) = update {
        manager.process_order_event(&update, &engine);
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().quantity(),
            Quantity::from(completed_qty)
        );
    }

    let mut fills = run_report_task(replay).await.unwrap();
    assert_eq!(fills.len(), 1);
    let mut fill = fills.pop().unwrap();
    assert_eq!(fill.venue_order_id, child);
    assert_eq!(fill.client_order_id, Some(client_order_id));
    assert!(matches!(
        manager
            .prepare_position_fill_report(&mut fill, &[])
            .unwrap(),
        PositionFillReportPreparation::Ready,
    ));
    let fill = ExecutionReport::Fill(Box::new(fill));

    manager.reconcile_execution_report(bundle.as_ref().unwrap_or(&fill), &engine);

    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Filled
    );
    manager.reconcile_execution_report(&fill, &engine);
    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("22542179")));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(completed_qty));
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].is_closed(), close_position);
    assert_eq!(positions[0].events.len(), 1 + usize::from(close_position));
    let trade = positions[0].events.last().unwrap();
    assert_eq!(trade.commission, Some(Money::from("0.01 USDT")));
    assert_eq!(trade.venue_order_id, child);
}

#[rstest]
#[case::promoted_without_algo_service(false, false)]
#[case::hedge_leg(true, false)]
#[case::hedge_leg_without_parent_side(true, true)]
#[tokio::test]
async fn test_futures_recovers_child_by_venue_id(
    #[case] hedge: bool,
    #[case] omit_algo_position_side: bool,
) {
    let missing = CommandResponse::VenueReject {
        code: -2013,
        msg: "Order does not exist.",
    };

    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses_and_hedge_mode(
        CommandResponses {
            actual_order_client_id: Some("venue-trigger-child"),
            submit: missing,
            omit_algo_position_side,
            algo_order_status: (!hedge).then_some("NEW"),
            algo_order_response: missing,
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
        hedge,
    )
    .await;

    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let id = ClientOrderId::from("test-algo-order-1");
    let child = VenueOrderId::from("22542179");
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    add_recovery_stop_to_cache(
        &cache,
        id,
        Some(if hedge {
            child
        } else {
            VenueOrderId::from("123456789")
        }),
        Some(Quantity::from("0.001")),
    );

    if !hedge {
        update_cached_venue_order_id(&cache, test_instrument_id(), id, child);
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    queries.lock().clear();

    let cmd = position_fill_command(&client, test_instrument_id()).await;

    let fills = run_report_task(client.generate_fill_reports_task(&cmd).unwrap())
        .await
        .unwrap();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].client_order_id, Some(id));
    assert_eq!(fills[0].venue_order_id, child);
    assert_eq!(fills[0].trade_id, TradeId::from("12345678"));
    assert_eq!(
        fills[0].venue_position_id,
        hedge.then(|| PositionId::from("BTCUSDT-PERP.BINANCE-SHORT"))
    );
    assert!(queries.lock().iter().any(|q| q.path == "order"
        && q.query.get("orderId").map(String::as_str) == Some("22542179")
        && !q.query.contains_key("origClientOrderId")));
}

#[rstest]
#[case::submitted(None, None, None, "0.002", Success, Success, false)]
#[case::reduced_with_dormant_stop(
    Some("22542179"),
    Some("0.005"),
    None,
    "0.001",
    Success,
    Success,
    false
)]
#[case::child_timeout(
    Some("22542179"),
    Some("0.005"),
    Some("order"),
    "0.002",
    DelayedSuccess,
    Success,
    false
)]
#[case::close_all_child_timeout(
    Some("123456789"),
    None,
    Some("order"),
    "0.002",
    DelayedSuccess,
    Success,
    false
)]
#[case::parent_timeout(
    Some("22542179"),
    None,
    Some("algoOrder"),
    "0.002",
    DelayedSuccess,
    DelayedSuccess,
    false
)]
#[case::regular_unavailable(None, None, None, "0.002", AmbiguousFailure, Success, false)]
#[case::regular_stalled(None, None, None, "0.002", DelayedSuccess, Success, false)]
#[case::algo_unavailable(
    Some("22542179"),
    None,
    None,
    "0.001",
    Success,
    AmbiguousFailure,
    false
)]
#[case::algo_stalled(Some("22542179"), None, None, "0.001", Success, DelayedSuccess, false)]
#[case::partial(None, None, None, "0.002", Success, Success, true)]
#[case::stale_parent(
    Some("22542179"),
    None,
    Some("order"),
    "0.002",
    DelayedSuccess,
    Success,
    false
)]
#[tokio::test]
async fn test_futures_recovers_reduce_only_stop_with_child_quantity(
    #[case] initial_id: Option<&str>,
    #[case] algo_quantity: Option<&'static str>,
    #[case] delayed: Option<&'static str>,
    #[case] completed_qty: &'static str,
    #[case] regular: CommandResponse,
    #[case] algo: CommandResponse,
    #[case] partial: bool,
) {
    let dormant_stop = algo_quantity.is_some() && delayed.is_none();
    let regular_only = matches!((initial_id, regular), (None, Success));

    // A lookup by the submitted ID can stall while the child remains available by orderId
    let (child_client_id, submit, actual_order_query) = match (initial_id, regular) {
        (None, AmbiguousFailure | DelayedSuccess) => ("venue-trigger-child", regular, Success),
        _ if dormant_stop => ("test-algo-order-1", DelayedSuccess, regular),
        _ => ("test-algo-order-1", regular, regular),
    };

    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            actual_order_client_id: Some(child_client_id),
            submit,
            actual_order_query,
            algo_order_response: algo,
            algo_order_status: match (delayed, initial_id, algo_quantity) {
                (Some("order"), Some("22542179"), None) => Some("NEW"),
                _ if regular_only || !matches!(algo, Success) => Some("TRIGGERING"),
                _ => None,
            },
            completed_qty,
            trade_qty: partial.then_some("0.001"),
            algo_quantity,
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let id = ClientOrderId::from("test-algo-order-1");
    let child = VenueOrderId::from("22542179");
    let quantity = Quantity::from(completed_qty);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    add_recovery_stop_to_cache(
        &cache,
        id,
        initial_id.map(VenueOrderId::from),
        Some(quantity),
    );

    if dormant_stop {
        add_recovery_stop_to_cache(&cache, ClientOrderId::from("dormant-stop"), None, None);
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    queries.lock().clear();

    let cmd = position_fill_command(&client, test_instrument_id()).await;
    if let Some(path) = delayed {
        let task = client.generate_fill_reports_task(&cmd).unwrap();
        let request = async move {
            task.collection.await;
            (task.finish)()
        };

        tokio::pin!(request);
        tokio::select! {
            _ = wait_for_query(&queries, path) => {}
            _ = &mut request => panic!("Expected delayed {path} lookup"),
        }
        tokio::time::pause();
        let err = tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .expect("Identity lookup exhausted the reconciliation deadline")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Binance Futures fill may belong to an unresolved submitted order"
        );
        let order = cache.borrow().order_owned(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("0.001"));
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).all(|event| !matches!(
                event,
                ExecutionEvent::Order(_) | ExecutionEvent::Report(_)
            ))
        );
        return;
    }

    let request = run_report_task(client.generate_fill_reports_task(&cmd).unwrap());
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);

    let fills = if initial_id.is_none() {
        assert_eq!(
            request.await.unwrap_err().to_string(),
            "Binance Futures fill awaits order reconciliation"
        );
        let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

        let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) = event else {
            panic!("Expected a quantity update, was {event:?}");
        };

        manager.process_order_event(&update, &engine);
        assert_eq!(cache.borrow().order(&id).unwrap().quantity(), quantity);
        assert_eq!(
            cache.borrow().order(&id).unwrap().venue_order_id(),
            Some(child)
        );

        if partial {
            let first = OrderFilledSpec::builder()
                .trader_id(test_trader_id())
                .strategy_id(test_strategy_id())
                .instrument_id(test_instrument_id())
                .client_order_id(id)
                .venue_order_id(child)
                .account_id(AccountId::from("BINANCE-001"))
                .trade_id(TradeId::from("12345679"))
                .order_side(OrderSide::Buy)
                .last_qty(Quantity::from("0.001"))
                .last_px(Price::from("50500.00"))
                .currency(Currency::USDT())
                .commission(Money::from("0.02 USDT"))
                .build();
            manager.process_order_event(&OrderEventAny::Filled(first), &engine);
            assert_eq!(
                cache.borrow().order(&id).unwrap().status(),
                OrderStatus::PartiallyFilled
            );
        }

        queries.lock().clear();
        let task = engine
            .borrow()
            .get_client(&BINANCE_CLIENT_ID)
            .unwrap()
            .generate_fill_reports_task(&cmd)
            .unwrap();
        let reports = run_report_task(task).await.unwrap();
        assert_eq!(
            queries.lock().iter().any(|query| query.path == "algoOrder"),
            !regular_only
        );
        reports
    } else {
        request.await.unwrap()
    };

    if dormant_stop {
        assert!(queries.lock().iter().any(|q| {
            q.query
                .get("clientAlgoId")
                .is_some_and(|id| id.ends_with("dormant-stop"))
        }));
    }

    let [mut fill] = fills.try_into().expect("expected the closing trade");
    assert_eq!(fill.client_order_id, Some(id));
    assert_eq!(fill.venue_order_id, child);
    assert!(matches!(
        manager
            .prepare_position_fill_report(&mut fill, &[])
            .unwrap(),
        PositionFillReportPreparation::Ready
    ));
    let trade = ExecutionReport::Fill(Box::new(fill));
    manager.reconcile_execution_report(&trade, &engine);
    manager.reconcile_execution_report(&trade, &engine);
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity(), quantity);
    assert_eq!(order.filled_qty(), quantity);

    let (trades, fee) = if partial {
        (
            vec![TradeId::from("12345679"), TradeId::from("12345678")],
            "0.03 USDT",
        )
    } else {
        (vec![TradeId::from("12345678")], "0.01 USDT")
    };

    assert_eq!(order.trade_ids(), trades.iter().collect::<Vec<_>>());
    assert_eq!(
        order.commissions().values().copied().collect::<Vec<_>>(),
        [Money::from(fee)]
    );
    assert!(
        cache
            .positions_open(None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
#[case::dormant(
    "NEW",
    CommandResponse::SuccessAfter(Duration::from_millis(375)),
    Success,
    false
)]
#[case::triggering(
    "TRIGGERING",
    CommandResponse::SuccessAfter(Duration::from_millis(375)),
    Success,
    false
)]
#[case::unavailable("NEW", AmbiguousFailure, Success, true)]
#[case::regular_first(
    "NEW",
    CommandResponse::SuccessAfter(Duration::from_millis(325)),
    CommandResponse::SuccessAfter(Duration::from_millis(125)),
    true
)]
#[case::algo_first(
    "NEW",
    CommandResponse::SuccessAfter(Duration::from_millis(375)),
    Success,
    true
)]
#[case::invalid_algo_status(
    "UNKNOWN",
    CommandResponse::SuccessAfter(Duration::from_millis(375)),
    Success,
    false
)]
#[tokio::test]
async fn test_futures_recovers_submitted_stop_with_delayed_child(
    #[case] status: &'static str,
    #[case] regular: CommandResponse,
    #[case] algo: CommandResponse,
    #[case] invalid_child: bool,
) {
    let id = ClientOrderId::from("test-algo-order-1");

    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            actual_order_client_id: Some("test-algo-order-1"),
            actual_order_query: regular,
            invalid_actual_order: invalid_child,
            algo_order_response: algo,
            algo_order_status: Some(status),
            ..Default::default()
        },
        ReportFixtureMode::DirectAlgo,
    )
    .await;

    let config = BinanceExecutionClientConfig {
        account_id: AccountId::from("BINANCE-001"),
        product_type: BinanceProductType::UsdM,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        use_ws_trading: false,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        max_retries: 0,
        ..Default::default()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);
    let mut client =
        create_test_execution_client_from_config(&config, cache.clone(), false).unwrap();
    add_test_account_to_cache(&cache, config.account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();
    add_recovery_stop_to_cache(&cache, id, None, None);
    queries.lock().clear();

    let command = position_fill_command(client.as_ref(), test_instrument_id()).await;
    let history = client.generate_fill_reports(command.clone()).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].venue_order_id, VenueOrderId::from("22542179"));
    assert_eq!(history[0].client_order_id, None);
    assert!(
        queries
            .lock()
            .iter()
            .all(|q| !matches!(q.path, "order" | "algoOrder"))
    );
    let task = client.generate_fill_reports_task(&command).unwrap();
    let request = async move {
        task.collection.await;
        (task.finish)()
    };

    tokio::pin!(request);

    if matches!(regular, CommandResponse::SuccessAfter(_)) {
        let start = tokio::time::Instant::now();
        tokio::select! {
            _ = wait_for_query(&queries, "order") => {}
            _ = &mut request => panic!("Expected a delayed child lookup"),
        }
        tokio::time::pause();
        // Include time spent observing the first request so its delayed response stays pending
        tokio::time::advance(Duration::from_millis(275).saturating_sub(start.elapsed())).await;
        tokio::time::resume();
    }

    let result = request.await;
    assert!(queries.lock().iter().any(|query| query.path == "algoOrder"));

    if invalid_child || status == "UNKNOWN" {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures fill may belong to an unresolved submitted order"
        );
    } else {
        let reports = result.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from("22542179"));
        assert_eq!(reports[0].client_order_id, Some(id));
    }
}

#[rstest]
#[case::dormant(None, Some("NEW"), true, false)]
#[case::canceled(None, Some("CANCELED"), true, false)]
#[case::expired(None, Some("EXPIRED"), true, false)]
#[case::triggering(None, Some("TRIGGERING"), true, false)]
#[case::bound(Some(true), Some("TRIGGERING"), true, false)]
#[case::retained(Some(false), Some("TRIGGERING"), true, false)]
#[case::regular_only(None, None, true, false)]
#[case::submitted(None, Some("NEW"), false, false)]
#[case::delayed_parent(None, Some("TRIGGERING"), true, true)]
#[tokio::test]
async fn test_futures_recovers_fills_with_unrelated_stop(
    #[case] owner_open: Option<bool>,
    #[case] status: Option<&'static str>,
    #[case] accepted: bool,
    #[case] delayed: bool,
) {
    let (mode, stop_id, trade_id) = if status.is_some() {
        (ReportFixtureMode::DirectAlgo, "123456789", "22542179")
    } else {
        (ReportFixtureMode::FillsOnly, "22542179", "8886774")
    };

    let missing = CommandResponse::VenueReject {
        code: -2013,
        msg: "Order does not exist.",
    };

    let (submit, algo_order_response) = match (delayed, owner_open) {
        (true, _) => (DelayedSuccess, Success),
        (_, Some(false)) => (missing, DelayedSuccess),
        _ => (missing, Success),
    };

    let (addr, queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            submit,
            algo_order_response,
            algo_order_after_regular: delayed,
            algo_order_status: status,
            actual_order_client_id: status.is_none().then_some("test-algo-order-1"),
            ..Default::default()
        },
        mode,
    )
    .await;

    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    add_recovery_stop_to_cache(
        &cache,
        ClientOrderId::from("test-algo-order-1"),
        accepted.then(|| VenueOrderId::from(stop_id)),
        None,
    );

    if let Some(open) = owner_open {
        add_accepted_limit_order_to_cache(
            &cache,
            test_instrument_id(),
            ClientOrderId::from("other-buy"),
            test_strategy_id(),
            OrderSide::Buy,
            VenueOrderId::from(trade_id),
            open,
        );

        if !open {
            cache
                .borrow_mut()
                .purge_order(ClientOrderId::from("other-buy"), false)
                .unwrap();
        }
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    queries.lock().clear();
    let command = position_fill_command(&client, test_instrument_id()).await;
    let task = client.generate_fill_reports_task(&command).unwrap();
    let request = async move {
        task.collection.await;
        (task.finish)()
    };

    let result = if owner_open == Some(false) || delayed {
        tokio::pin!(request);
        tokio::select! {
            _ = wait_for_query(&queries, "algoOrder") => {}
            _ = &mut request => panic!("Expected a delayed order lookup"),
        }
        tokio::time::pause();

        let timeout = if delayed {
            tokio::time::advance(Duration::from_millis(275)).await;
            tokio::time::resume();
            Duration::from_millis(700)
        } else {
            Duration::from_millis(2500)
        };

        tokio::time::timeout(timeout, request).await.unwrap()
    } else {
        request.await
    };

    if owner_open.is_none() && status == Some("TRIGGERING") {
        assert_eq!(
            queries.lock().iter().any(|query| query.path == "order"),
            delayed
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures fill may belong to an unresolved submitted order"
        );
    } else {
        let reports = result.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from(trade_id));
        assert_eq!(reports[0].client_order_id, None);
    }

    assert_eq!(
        queries
            .lock()
            .iter()
            .any(|query| matches!(query.path, "order" | "algoOrder")),
        owner_open != Some(true)
    );
}

#[rstest]
#[case::older(1, "NEW", OrderStatus::Accepted, "0.003", "50100.00")]
#[case::tie(0, "NEW", OrderStatus::Accepted, "0.003", "50100.00")]
#[case::cancel(0, "CANCELED", OrderStatus::Canceled, "0.003", "50100.00")]
#[case::filled(0, "FILLED", OrderStatus::Filled, "0.001", "50100.00")]
#[case::newer(-1, "NEW", OrderStatus::Accepted, "0.001", "50000.00")]
#[tokio::test]
async fn test_query_order_preserves_amended_limit_without_trades(
    #[case] offset: i64,
    #[case] status: &'static str,
    #[case] expected_status: OrderStatus,
    #[case] quantity: &str,
    #[case] price: &str,
) {
    let completed_qty = if expected_status == OrderStatus::Filled {
        "0.001"
    } else {
        "0"
    };

    let (addr, _, _, _) =
        start_delayed_trade_server(completed_qty, None, Some((status, "0.001", false)), None).await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let id = ClientOrderId::from("venue-trigger-child");
    let venue_id = VenueOrderId::from("22542179");
    let account = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    let order = add_limit_order_to_cache(&cache, id);
    let accepted = TestOrderEventStubs::accepted(&order, account, venue_id);
    cache.borrow_mut().update_order(&accepted).unwrap();
    let ts = load_fixture("order_response.json")["updateTime"]
        .as_u64()
        .unwrap();
    let update = OrderUpdatedSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .account_id(account)
        .venue_order_id(venue_id)
        .quantity(Quantity::from("0.003"))
        .price(Price::from("50100.00"))
        .ts_event(UnixNanos::from_millis(
            ts.checked_add_signed(offset).unwrap(),
        ))
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Updated(update))
        .unwrap();

    if expected_status == OrderStatus::Filled {
        let fill = OrderFilledSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(id)
            .venue_order_id(venue_id)
            .account_id(account)
            .trade_id(TradeId::from("12345678"))
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("0.001"))
            .last_px(Price::from("50000.00"))
            .currency(Currency::USDT())
            .ts_event(UnixNanos::from_millis(ts))
            .build();
        let partial = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(fill))
            .unwrap();
        assert_eq!(partial.status(), OrderStatus::PartiallyFilled);
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            id,
            Some(venue_id),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            None,
            None,
            None,
        ))
        .unwrap();

    let ExecutionEvent::Report(ExecutionReport::Order(report)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected an order status report");
    };

    assert_eq!(report.client_order_id, Some(id));
    assert_eq!(report.venue_order_id, venue_id);
    assert_eq!(report.order_status, expected_status);
    assert_eq!(report.quantity, Quantity::from(quantity));
    assert_eq!(report.filled_qty, Quantity::from(completed_qty));
    assert_eq!(report.price, Some(Price::from(price)));
    assert_eq!(report.ts_last, UnixNanos::from_millis(ts));

    if expected_status == OrderStatus::Filled {
        let (mut manager, engine) =
            execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
        manager.reconcile_execution_report(&ExecutionReport::Order(report), &engine);
        let order = cache.borrow().order_owned(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("0.001"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    }
}

#[rstest]
#[case::same_millisecond(0, false, ("0.001", "0.003"), OrderStatus::Filled, "0.004", "50100.00")]
#[case::partial_at_amended_quantity(0, false, ("0.001", "0.004"), OrderStatus::PartiallyFilled, "0.005", "50100.00")]
#[case::terminal_downsize(0, true, ("0.004", "0.005"), OrderStatus::Filled, "0.004", "50100.00")]
#[case::after_amendment(1, false, ("0.001", "0.003"), OrderStatus::Filled, "0.004", "50000.00")]
#[case::newer_reconciliation(1, false, ("0.001", "0.003"), OrderStatus::PartiallyFilled, "0.006", "50200.00")]
#[case::newer_close_reconciliation(1, true, ("0.001", "0.003"), OrderStatus::PartiallyFilled, "0.006", "50200.00")]
#[case::newer_pending_cancel_reconciliation(1, false, ("0.001", "0.004"), OrderStatus::PendingCancel, "0.006", "50200.00")]
#[tokio::test]
async fn test_query_order_reconciles_amended_limit_with_trade(
    #[case] elapsed_ms: u64,
    #[case] reduce_only: bool,
    #[case] quantities: (&str, &str),
    #[case] final_status: OrderStatus,
    #[case] final_qty: &str,
    #[case] final_price: &str,
) {
    let (initial_qty, amended_qty) = quantities;
    let pending_cancel = final_status == OrderStatus::PendingCancel;
    let filled_qty = if pending_cancel { "0.002" } else { "0.004" };
    let partial = final_status == OrderStatus::PartiallyFilled || pending_cancel;
    let actual = if partial {
        ("PARTIALLY_FILLED", "0.005", reduce_only)
    } else {
        ("FILLED", "0.004", reduce_only)
    };

    let (addr, injector, trades, _) =
        start_delayed_trade_server(filled_qty, None, Some(actual), None).await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    let id = ClientOrderId::from("venue-trigger-child");
    let venue_id = VenueOrderId::from("22542179");
    let account = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(initial_qty))
        .price(Price::from("50000.00"))
        .reduce_only(reduce_only)
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account, venue_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    let ts = load_fixture("order_response.json")["updateTime"]
        .as_u64()
        .unwrap();
    let mut update: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    update["T"] = json!(ts - elapsed_ms);
    update["E"] = json!(ts + 1);
    update["o"]["T"] = json!(ts - elapsed_ms);
    update["o"]["c"] = json!(encode_broker_id(&id, BINANCE_NAUTILUS_FUTURES_BROKER_ID));
    update["o"]["i"] = json!(22_542_179);
    update["o"]["o"] = json!("LIMIT");
    update["o"]["ot"] = json!("LIMIT");
    update["o"]["sp"] = json!("0");
    update["o"]["ps"] = json!("BOTH");
    update["o"]["x"] = json!("AMENDMENT");
    update["o"]["q"] = json!(amended_qty);
    update["o"]["p"] = json!("50100.00");
    update["o"]["R"] = json!(reduce_only);
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;
    injector.send(update.to_string()).unwrap();

    let ExecutionEvent::Order(amendment @ OrderEventAny::Updated(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected limit amendment");
    };

    let amended = cache.borrow_mut().update_order(&amendment).unwrap();
    assert_eq!(amended.quantity(), Quantity::from(amended_qty));
    assert_eq!(amended.price(), Some(Price::from("50100.00")));

    if pending_cancel {
        let pending = OrderPendingCancelSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(id)
            .venue_order_id(venue_id)
            .account_id(account)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();
    }

    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            id,
            Some(venue_id),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            None,
            None,
            None,
        ))
        .unwrap();
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));

    if partial && elapsed_ms > 0 {
        tokio::time::timeout(Duration::from_secs(5), trades.requested.notified())
            .await
            .unwrap();
        let newer = OrderUpdatedSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(id)
            .account_id(account)
            .venue_order_id(venue_id)
            .quantity(Quantity::from("0.006"))
            .price(Price::from("50200.00"))
            .ts_event(UnixNanos::from_millis(ts + 2))
            .reconciliation(true)
            .build();
        manager.process_order_event(&OrderEventAny::Updated(newer), &engine);
    }

    trades.release.notify_one();

    let ExecutionEvent::Report(report @ ExecutionReport::OrderWithFills(..)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected recovered trade");
    };

    manager.reconcile_execution_report(&report, &engine);
    let order = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(order.status(), final_status);
    assert_eq!(order.venue_order_id(), Some(venue_id));
    assert_eq!(order.quantity(), Quantity::from(final_qty));
    assert_eq!(order.price(), Some(Price::from(final_price)));
    assert_eq!(order.filled_qty(), Quantity::from(filled_qty));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    assert_eq!(amended.ts_last(), UnixNanos::from_millis(ts - elapsed_ms));
}

#[rstest]
#[case::close(true, "0.005", "0.001", OrderStatus::Filled, "0.001")]
#[case::missed_upsize(false, "0.002", "0.006", OrderStatus::Canceled, "0.002")]
#[tokio::test]
async fn test_query_order_recovers_pending_cancel_trades(
    #[case] reduce_only: bool,
    #[case] initial_qty: &str,
    #[case] venue_qty: &'static str,
    #[case] expected_status: OrderStatus,
    #[case] filled_qty: &str,
) {
    let (addr, id, venue_id, side) = if reduce_only {
        let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
            CommandResponses::default(),
            ReportFixtureMode::Closing,
        )
        .await;
        (addr, "close-order", "8886775", OrderSide::Sell)
    } else {
        let (addr, _, trades, _) = start_delayed_trade_server(
            "0.002",
            None,
            Some(("CANCELED", venue_qty, false)),
            Some("split"),
        )
        .await;
        trades.release.notify_one();
        (addr, "venue-trigger-child", "22542179", OrderSide::Buy)
    };

    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let account = AccountId::from("BINANCE-001");
    let id = ClientOrderId::from(id);
    let venue_id = VenueOrderId::from(venue_id);
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .side(side)
        .quantity(Quantity::from(initial_qty))
        .price(Price::from(if reduce_only {
            "50000.00"
        } else {
            "50100.00"
        }))
        .reduce_only(reduce_only)
        .build();

    let accepted = TestOrderEventStubs::accepted(&order, account, venue_id);
    let pending = OrderPendingCancelSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .venue_order_id(venue_id)
        .account_id(account)
        .build();
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending))
        .unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            id,
            Some(venue_id),
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            None,
            None,
            None,
        ))
        .unwrap();
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));

    if reduce_only {
        let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) =
            recv_until(&mut rx, is_order_or_report).await
        else {
            panic!("Expected resize before query fills");
        };

        manager.process_order_event(&update, &engine);
        let resized = cache.borrow().order_owned(&id).unwrap();
        assert_eq!(resized.status(), OrderStatus::PendingCancel);
        assert_eq!(resized.quantity(), Quantity::from(venue_qty));
    }

    let ExecutionEvent::Report(report @ ExecutionReport::OrderWithFills(..)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected recovered trades");
    };

    manager.reconcile_execution_report(&report, &engine);
    assert_eq!(
        cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from(filled_qty)
    );
    manager.reconcile_execution_report(&report, &engine);
    let order = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(order.status(), expected_status);
    assert_eq!(order.quantity(), Quantity::from(venue_qty));
    assert_eq!(order.price(), Some(Price::from("50000.00")));
    assert_eq!(order.filled_qty(), Quantity::from(filled_qty));

    if reduce_only {
        assert_eq!(order.trade_ids(), vec![&TradeId::from("12345679")]);
    } else {
        assert_eq!(
            order.trade_ids(),
            vec![&TradeId::from("12345678"), &TradeId::from("12345679")]
        );
        assert_eq!(order.leaves_qty(), Quantity::from("0.004"));
    }
}

#[rstest]
#[case::stale(
    BinanceProductType::UsdM,
    CommandResponse::Success,
    OrderStatus::Submitted,
    false
)]
#[case::bound(
    BinanceProductType::UsdM,
    CommandResponse::Success,
    OrderStatus::Submitted,
    true
)]
#[case::accepted(
    BinanceProductType::UsdM,
    CommandResponse::Success,
    OrderStatus::Accepted,
    true
)]
#[case::cancel_before_ack(
    BinanceProductType::CoinM,
    CommandResponse::Success,
    OrderStatus::PendingCancel,
    false
)]
#[case::cancel_bound(
    BinanceProductType::CoinM,
    CommandResponse::Success,
    OrderStatus::PendingCancel,
    true
)]
#[case::accepted_coin(
    BinanceProductType::CoinM,
    CommandResponse::Success,
    OrderStatus::Accepted,
    true
)]
#[case::missing(BinanceProductType::UsdM, CommandResponse::VenueReject { code: -2013, msg: "Order does not exist." }, OrderStatus::Submitted, false)]
#[case::unavailable(BinanceProductType::UsdM, CommandResponse::VenueReject { code: -1121, msg: "Invalid symbol." }, OrderStatus::Submitted, false)]
#[tokio::test]
async fn test_futures_recovers_reduce_only_fill_before_order_status(
    #[case] product: BinanceProductType,
    #[case] actual_order_query: CommandResponse,
    #[case] initial: OrderStatus,
    #[case] bound: bool,
) {
    let responses = CommandResponses {
        actual_order_query,
        actual_order_status: "NEW",
        completed_qty: "0",
        ..Default::default()
    };

    let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
        responses,
        ReportFixtureMode::Closing,
    )
    .await;
    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product,
    );
    let account_id = AccountId::from("BINANCE-001");
    let open_id = ClientOrderId::from(SEED_CLIENT_ORDER_ID);
    let close_id = ClientOrderId::from("close-order");
    add_test_account_to_cache(&cache, account_id);

    let (instrument_id, qty, commission) = if product == BinanceProductType::CoinM {
        let info: BinanceFuturesCoinExchangeInfo =
            serde_json::from_value(exchange_info_coinm_response()).unwrap();
        let ts = UnixNanos::default();
        let instrument = parse_coinm_instrument(&info.symbols[0], ts, ts).unwrap();
        let id = instrument.id();
        cache.borrow_mut().add_instrument(instrument).unwrap();
        (id, Quantity::from("1"), Money::from("0.000002 BTC"))
    } else {
        add_test_instrument_to_cache(&cache);

        (
            test_instrument_id(),
            Quantity::from("0.001"),
            Money::from("0.02 USDT"),
        )
    };

    let original = if product == BinanceProductType::CoinM {
        Quantity::from("5")
    } else {
        Quantity::from("0.005")
    };

    let add_order = |id, side| {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(id)
            .side(side)
            .quantity(if side == OrderSide::Sell {
                original
            } else {
                qty
            })
            .price(Price::from("50000.00"))
            .reduce_only(side == OrderSide::Sell)
            .build();

        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        order
    };

    let open = add_order(open_id, OrderSide::Buy);
    let close = add_order(close_id, OrderSide::Sell);
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&close, account_id))
        .unwrap();

    if initial == OrderStatus::Accepted {
        let accepted =
            TestOrderEventStubs::accepted(&close, account_id, VenueOrderId::from("8886775"));
        cache.borrow_mut().update_order(&accepted).unwrap();
    } else if bound {
        let event = OrderUpdatedSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(close_id)
            .account_id(account_id)
            .venue_order_id(VenueOrderId::from("8886775"))
            .quantity(original)
            .price(Price::from("50000.00"))
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(event))
            .unwrap();
    }

    if initial == OrderStatus::PendingCancel {
        let pending = OrderPendingCancelSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(close_id)
            .account_id(account_id)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    let mut command = position_fill_command(&client, instrument_id).await;
    if initial == OrderStatus::Accepted {
        let mut history = command.clone();
        let direct = client.generate_fill_reports(history.clone()).await.unwrap();
        assert_eq!(direct.len(), 2);
        history.start = Some(direct[1].ts_event + DurationNanos::new(1));
        let outside = run_report_task(client.generate_fill_reports_task(&history).unwrap())
            .await
            .unwrap();
        assert!(outside.is_empty());
        history.correlation_id = Some(nautilus_core::UUID4::new());
        let worker = run_report_task(client.generate_fill_reports_task(&history).unwrap())
            .await
            .unwrap();
        assert_eq!(worker.len(), 2);
        assert_eq!(direct[1].trade_id, TradeId::from("12345679"));
        assert_eq!(worker[1].client_order_id, None);
        assert_eq!(direct[1].client_order_id, None);

        let previous = command.clone();
        let superseded = client.generate_fill_reports_task(&command).unwrap();
        command = position_fill_command(&client, instrument_id).await;
        command.start = Some(direct[1].ts_event);
        command.end = command.start;
        let stale = run_report_task(client.generate_fill_reports_task(&previous).unwrap())
            .await
            .unwrap();
        assert_eq!(stale.len(), 2);
        assert_eq!(stale[1].trade_id, TradeId::from("12345679"));
        assert_eq!(stale[1].client_order_id, None);
        let err = run_report_task(superseded).await.unwrap_err();
        assert_eq!(err.to_string(), "Binance Futures position check superseded");
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|event| !is_order_or_report(&event)));
    }

    let result = run_report_task(client.generate_fill_reports_task(&command).unwrap()).await;

    if !matches!(actual_order_query, CommandResponse::Success) {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Binance Futures fill may belong to an unresolved submitted order"
        );
        let task = client.generate_fill_reports_task(&command).unwrap();
        add_accepted_limit_order_to_cache(
            &cache,
            instrument_id,
            ClientOrderId::from("other-sell"),
            test_strategy_id(),
            OrderSide::Sell,
            VenueOrderId::from("8886775"),
            true,
        );
        let reports = run_report_task(task).await.unwrap();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].trade_id, TradeId::from("12345679"));
        assert_eq!(reports[1].client_order_id, None);
        return;
    }

    assert_eq!(
        result.unwrap_err().to_string(),
        "Binance Futures fill awaits order reconciliation"
    );
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);

    let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) =
        recv_until(&mut rx, is_order_or_report).await
    else {
        panic!("Expected reduce-only resize before fill");
    };

    manager.process_order_event(&update, &engine);
    assert_eq!(cache.borrow().order(&close_id).unwrap().quantity(), qty);

    if initial == OrderStatus::Submitted {
        let ExecutionEvent::Report(status @ ExecutionReport::Order(_)) =
            recv_until(&mut rx, is_order_or_report).await
        else {
            panic!("Expected venue order report");
        };

        manager.reconcile_execution_report(&status, &engine);
    }

    let current = cache.borrow().order_owned(&close_id).unwrap();
    assert_eq!(
        current.status(),
        if initial == OrderStatus::PendingCancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Accepted
        }
    );
    assert_eq!(current.filled_qty(), Quantity::zero(qty.precision));
    let task = engine
        .borrow()
        .get_client(&BINANCE_CLIENT_ID)
        .unwrap()
        .generate_fill_reports_task(&command)
        .unwrap();
    let [mut opening, closing] = run_report_task(task)
        .await
        .unwrap()
        .try_into()
        .expect("expected two fills");
    assert_eq!(opening.client_order_id, None);
    assert_eq!(closing.client_order_id, Some(close_id));

    manager.process_order_event(&TestOrderEventStubs::submitted(&open, account_id), &engine);
    opening.client_order_id = Some(open_id);
    manager.reconcile_execution_report(&ExecutionReport::Fill(Box::new(opening)), &engine);
    assert_eq!(
        cache
            .borrow()
            .positions_open(None, None, None, None, None)
            .len(),
        1
    );

    let report = ExecutionReport::Fill(Box::new(closing));
    manager.reconcile_execution_report(&report, &engine);
    manager.reconcile_execution_report(&report, &engine);

    let cache = cache.borrow();
    let order = cache.order(&close_id).unwrap();
    assert_eq!(cache.orders(None, None, None, None, None).len(), 2);
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("8886775")));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345679")]);
    assert_eq!(order.quantity(), qty);
    assert_eq!(order.filled_qty(), qty);
    assert_eq!(
        order.commissions().values().copied().collect::<Vec<_>>(),
        [commission]
    );
    assert!(
        cache
            .positions_open(None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
#[case(ReportFixtureMode::Completed, OrderType::Limit)]
#[case(ReportFixtureMode::CompletedAlgo, OrderType::StopMarket)]
#[tokio::test]
async fn test_generate_mass_status_restores_completed_seed_without_duplicate_exposure(
    #[case] mode: ReportFixtureMode,
    #[case] order_type: OrderType,
    #[values(1, 5)] lookback_mins: u64,
) {
    let (addr, _) =
        start_exec_test_server_with_query_capture_and_responses(CommandResponses::default(), mode)
            .await;
    let (client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let client: Box<dyn ExecutionClient> = Box::new(client);

    #[cfg(feature = "python")]
    let client = {
        drop(client);
        super::super::python::create_execution_client(
            BinanceProductType::UsdM,
            &format!("http://{addr}"),
            &format!("ws://{addr}/ws"),
            cache.clone(),
        )
    };

    let mut client = client;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = test_instrument_id();
    let client_order_id = ClientOrderId::from(SEED_CLIENT_ORDER_ID);
    let venue_order_id = VenueOrderId::from("8886774");
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    cache
        .borrow_mut()
        .register_external_order_claims(test_strategy_id(), &[instrument_id])
        .unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client
        .generate_mass_status(Some(lookback_mins))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    assert_eq!(orders.len(), 1);
    let report = &orders[&venue_order_id];
    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.order_type, order_type);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.quantity, Quantity::from("0.001"));
    assert_eq!(report.filled_qty, Quantity::from("0.001"));
    assert_eq!(report.avg_px, Some(dec!(50000)));
    assert_eq!(report.venue_position_id, None);
    assert_eq!(fills[&venue_order_id].len(), 1);
    assert_eq!(
        fills[&venue_order_id][0].trade_id,
        TradeId::from("12345678")
    );
    assert_eq!(
        fills[&venue_order_id][0].commission,
        Money::from("0.01 USDT")
    );
    assert!(status.reports_complete());

    let (mut manager, engine) =
        super::super::execution_reconciliation(cache.clone(), test_trader_id(), client);
    engine
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);

    let result = manager.reconcile_execution_mass_status(&status, &engine);
    let replay = manager.reconcile_execution_mass_status(&status, &engine);
    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    let positions = cache.positions_open(None, None, None, None, None);

    assert!(result.unresolved_positions.is_empty());
    assert_eq!(result.external_orders.len(), 1);
    assert!(replay.events.is_empty());
    assert!(replay.unresolved_positions.is_empty());
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert_eq!(order.strategy_id(), test_strategy_id());
    assert_eq!(order.account_id(), Some(account_id));
    assert_eq!(order.instrument_id(), instrument_id);
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity(), Quantity::from("0.001"));
    assert_eq!(order.filled_qty(), Quantity::from("0.001"));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("12345678")]);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].strategy_id, test_strategy_id());
    assert_eq!(positions[0].account_id, account_id);
    assert_eq!(positions[0].instrument_id, instrument_id);
    assert_eq!(positions[0].quantity, Quantity::from("0.001"));
    assert_eq!(positions[0].avg_px_open, dec!(50000));
    assert_eq!(positions[0].events.len(), 1);
    assert_eq!(positions[0].events[0].trade_id, TradeId::from("12345678"));
}

#[rstest]
#[case::regular(ReportFixtureMode::Completed)]
#[case::algo(ReportFixtureMode::CompletedAlgo)]
#[tokio::test]
async fn test_completed_history_respects_position_ids(
    #[case] mode: ReportFixtureMode,
    #[values(true, false)] use_position_ids: bool,
) {
    let (addr, _) = start_exec_test_server_with_query_capture_and_responses_and_hedge_mode(
        CommandResponses::default(),
        mode,
        true,
    )
    .await;
    let (mut client, _rx, cache) = create_test_execution_client_with_position_ids(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        use_position_ids,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    cache
        .borrow_mut()
        .register_external_order_claims(test_strategy_id(), &[test_instrument_id()])
        .unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client.generate_mass_status(Some(1)).await.unwrap().unwrap();
    let orders = status.order_reports();
    let report = &orders[&VenueOrderId::from("8886774")];
    let expected = use_position_ids.then(|| PositionId::from("BTCUSDT-PERP.BINANCE-LONG"));

    assert_eq!(orders.len(), 1);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from(SEED_CLIENT_ORDER_ID))
    );
    assert_eq!(report.venue_position_id, expected);
    assert_eq!(
        status.fill_reports()[&report.venue_order_id][0].venue_position_id,
        expected
    );
    assert!(status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_mass_status_history_failure_preserves_successful_reports() {
    let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::HistoryFailure,
    )
    .await;
    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client.generate_mass_status(Some(1)).await.unwrap().unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 2);
    assert_eq!(
        orders[&VenueOrderId::from("12345678")].order_status,
        OrderStatus::Accepted
    );
    assert_eq!(fills.len(), 1);
    assert_eq!(
        fills[&VenueOrderId::from("8886774")][0].trade_id,
        TradeId::from("12345678")
    );
    assert_eq!(status.position_reports()[&test_instrument_id()].len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_missing_algo_child_preserves_other_completed_history() {
    let responses = CommandResponses {
        actual_order_query: CommandResponse::VenueReject {
            code: -2013,
            msg: "Order does not exist",
        },
        ..Default::default()
    };

    let (addr, captured) = start_exec_test_server_with_query_capture_and_responses(
        responses,
        ReportFixtureMode::CompletedAlgoMissingChild,
    )
    .await;
    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client.generate_mass_status(Some(1)).await.unwrap().unwrap();
    let orders = status.order_reports();
    let seed = &orders[&VenueOrderId::from("8886774")];
    let canceled = &orders[&VenueOrderId::from("22542179")];

    assert_eq!(orders.len(), 2);
    assert_eq!(
        seed.client_order_id,
        Some(ClientOrderId::from(SEED_CLIENT_ORDER_ID))
    );
    assert_eq!(seed.order_status, OrderStatus::Filled);
    assert_eq!(seed.filled_qty, Quantity::from("0.001"));
    assert_eq!(
        canceled.client_order_id,
        Some(ClientOrderId::from("purged-child"))
    );
    assert_eq!(canceled.order_status, OrderStatus::Canceled);
    assert_eq!(canceled.order_type, OrderType::StopMarket);
    assert_eq!(canceled.quantity, Quantity::from("0.001"));
    assert_eq!(canceled.filled_qty, Quantity::from("0.000"));
    assert_eq!(
        status.fill_reports()[&seed.venue_order_id][0].trade_id,
        TradeId::from("12345678")
    );
    assert!(status.reports_complete());
    assert_eq!(
        captured
            .lock()
            .iter()
            .filter(|query| query.path == "order")
            .count(),
        1
    );
}

#[rstest]
#[case("quotes", "USDT")]
#[case("bases", "BTC")]
#[case("contract_types", "PERPETUAL")]
#[tokio::test]
async fn test_broad_provider_filters_do_not_scan_futures_history(
    #[case] filter: &str,
    #[case] value: &str,
) {
    let (addr, captured) = start_exec_test_server_with_query_capture().await;

    let provider = BinanceInstrumentProviderConfig {
        filters: HashMap::from([(filter.to_string(), json!([value]))]),
        ..Default::default()
    };

    let (mut client, _rx, cache) = create_test_execution_client_with_config(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        BinanceProductType::UsdM,
        None,
        provider,
        true,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client.generate_mass_status(Some(1)).await.unwrap().unwrap();
    assert!(status.order_reports().is_empty());
    assert!(status.fill_reports().is_empty());
    assert!(status.reports_complete());
    assert!(
        captured
            .lock()
            .iter()
            .all(|query| !matches!(query.path, "allOrders" | "allAlgoOrders" | "userTrades"))
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_uses_execution_instruments_without_shared_cache() {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = test_instrument_id();
    add_test_account_to_cache(&cache, account_id);

    client.start().unwrap();
    client.connect().await.unwrap();

    assert!(cache.borrow().instrument(&instrument_id).is_none());

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let order_reports = mass_status.order_reports();
    let position_reports = mass_status.position_reports();
    let fill_reports = mass_status.fill_reports();
    let regular = order_reports.get(&VenueOrderId::from("12345678")).unwrap();
    let algo = order_reports.get(&VenueOrderId::from("123456789")).unwrap();
    let position = &position_reports.get(&instrument_id).unwrap()[0];
    let fill = &fill_reports.get(&VenueOrderId::from("8886774")).unwrap()[0];

    assert_eq!(order_reports.len(), 2);
    assert_eq!(regular.account_id, account_id);
    assert_eq!(regular.instrument_id, instrument_id);
    assert_eq!(regular.order_side, Some(OrderSide::Buy));
    assert_eq!(regular.order_type, OrderType::Limit);
    assert_eq!(regular.order_status, OrderStatus::Accepted);
    assert_eq!(regular.quantity, Quantity::from("0.001"));
    assert_eq!(regular.quantity.precision, 3);
    assert_eq!(regular.filled_qty, Quantity::from("0.000"));
    assert_eq!(regular.filled_qty.precision, 3);
    assert_eq!(regular.price, Some(Price::from("50000.00")));
    assert_eq!(regular.price.unwrap().precision, 2);
    assert_eq!(algo.account_id, account_id);
    assert_eq!(algo.instrument_id, instrument_id);
    assert_eq!(algo.order_side, Some(OrderSide::Buy));
    assert_eq!(algo.order_type, OrderType::StopMarket);
    assert_eq!(algo.order_status, OrderStatus::Accepted);
    assert_eq!(algo.quantity, Quantity::from("0.001"));
    assert_eq!(algo.quantity.precision, 3);
    assert_eq!(algo.trigger_price, Some(Price::from("45000.00")));
    assert_eq!(algo.trigger_price.unwrap().precision, 2);
    assert_eq!(position_reports.len(), 1);
    assert_eq!(position.account_id, account_id);
    assert_eq!(position.instrument_id, instrument_id);
    assert_eq!(position.position_side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from("0.001"));
    assert_eq!(position.quantity.precision, 3);
    assert_eq!(
        position.avg_px_open,
        Some(rust_decimal_macros::dec!(50000.0))
    );
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(fill.account_id, account_id);
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.venue_order_id, VenueOrderId::from("8886774"));
    assert_eq!(fill.trade_id, TradeId::from("12345678"));
    assert_eq!(fill.order_side, OrderSide::Buy);
    assert_eq!(fill.last_qty, Quantity::from("0.001"));
    assert_eq!(fill.last_qty.precision, 3);
    assert_eq!(fill.last_px, Price::from("7100.50"));
    assert_eq!(fill.last_px.precision, 2);
    assert_eq!(fill.commission, Money::from("0.01000000 USDT"));
    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_restores_close_position_quantities() {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::ClosePosition,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let reports = mass_status.order_reports();
    let close_long = reports.get(&VenueOrderId::from("123456790")).unwrap();
    let close_short = reports.get(&VenueOrderId::from("123456791")).unwrap();
    let ordinary = reports.get(&VenueOrderId::from("123456792")).unwrap();
    let venue_zero = reports.get(&VenueOrderId::from("123456793")).unwrap();
    let invalid_side = reports.get(&VenueOrderId::from("123456794")).unwrap();

    assert_eq!(reports.len(), 5);
    assert_eq!(close_long.order_side, Some(OrderSide::Sell));
    assert_eq!(close_long.order_type, OrderType::StopMarket);
    assert_eq!(close_long.quantity, Quantity::from("0.005"));
    assert!(close_long.reduce_only);
    assert_eq!(close_short.order_side, Some(OrderSide::Buy));
    assert_eq!(close_short.order_type, OrderType::StopMarket);
    assert_eq!(close_short.quantity, Quantity::from("0.002"));
    assert!(close_short.reduce_only);
    assert_eq!(ordinary.quantity, Quantity::from("0.000"));
    assert!(ordinary.reduce_only);
    assert_eq!(venue_zero.quantity, Quantity::from("0.005"));
    assert!(venue_zero.reduce_only);
    assert_eq!(invalid_side.quantity, Quantity::from("0.000"));
    assert!(invalid_side.reduce_only);
}

#[rstest]
#[tokio::test]
async fn test_generate_open_order_reports_restores_close_position_quantities() {
    let logger = capture_position_logs();
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::ClosePosition,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mut cmd = GenerateOrderStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        true,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    cmd.log_receipt_level = LogLevel::Off;
    let reports = logger
        .scope(client.generate_order_status_reports(&cmd))
        .await
        .unwrap();
    let task = client.generate_order_status_reports_task(&cmd).unwrap();
    let mut worker = logger.run_report_task(task).await.unwrap();
    for (actual, expected) in worker.iter_mut().zip(&reports) {
        actual.report_id = expected.report_id;
        actual.ts_init = expected.ts_init;
    }

    assert_eq!(worker, reports);
    let receipt_logs: Vec<_> = logger
        .take_records()
        .into_iter()
        .filter(|(_, message)| message.starts_with("Received "))
        .collect();
    let close_long = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("123456790"))
        .unwrap();
    let close_short = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("123456791"))
        .unwrap();
    let ordinary = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("123456792"))
        .unwrap();
    let venue_zero = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("123456793"))
        .unwrap();
    let invalid_side = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("123456794"))
        .unwrap();

    assert_eq!(receipt_logs, vec![]);
    assert_eq!(reports.len(), 5);
    assert_eq!(close_long.quantity, Quantity::from("0.005"));
    assert!(close_long.reduce_only);
    assert_eq!(close_short.quantity, Quantity::from("0.002"));
    assert!(close_short.reduce_only);
    assert_eq!(ordinary.quantity, Quantity::from("0.000"));
    assert!(ordinary.reduce_only);
    assert_eq!(venue_zero.quantity, Quantity::from("0.005"));
    assert!(venue_zero.reduce_only);
    assert_eq!(invalid_side.quantity, Quantity::from("0.000"));
    assert!(invalid_side.reduce_only);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_preserves_regular_and_algo_gtd_expiry() {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Gtd,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let reports = mass_status.order_reports();

    assert_eq!(reports.len(), 2);
    assert!(reports.values().all(|report| {
        report.time_in_force == TimeInForce::Gtd
            && report.expire_time == Some(UnixNanos::from_millis(1_700_000_601_000))
    }));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_on_invalid_fill() {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::InvalidFill,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let error = client.generate_mass_status(Some(60)).await.unwrap_err();

    assert!(error.to_string().contains("commission"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotFault {
    None,
    MissingOrder,
    MalformedOrder,
    MalformedFill,
    OrderSource,
    FillSource,
    FillPageSource,
    AlgoSource,
    MalformedAlgo,
    ForeignHistoryRows,
    InvalidHistoryTimes,
    InvalidFillTime,
    Commission,
    CommissionAndMalformedFill,
    CommissionAndMissingSymbol,
    CommissionAndInvalidTime,
    WrongInstrumentLinkage,
    HistoricalCollision,
    ClosedOrderCollision,
    OrphanCollision,
    EarlierCollidingFill,
    ActiveCollision,
    HistoricalClientOrderCollision,
    ActiveClientOrderCollision,
    ReusedClientOrderId,
    HistoricalAlgoPromotion,
    ActiveAlgoPromotion,
    FinishedAlgoPromotion,
    StaleAlgoHistory,
    InvalidAlgoChildQty,
    MissingActiveAlgoChild,
}

impl SnapshotFault {
    fn has_finished_algo(self) -> bool {
        matches!(
            self,
            Self::FinishedAlgoPromotion | Self::StaleAlgoHistory | Self::InvalidAlgoChildQty
        )
    }
}

#[derive(Default)]
struct SnapshotDelay {
    requested: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

fn snapshot_instruments(product: BinanceProductType) -> [InstrumentId; 2] {
    match product {
        BinanceProductType::UsdM => ["BTCUSDT-PERP.BINANCE", "BTCUSDT_260925.BINANCE"],
        BinanceProductType::CoinM => ["BTCUSD_260925.BINANCE", "BTCUSD_261225.BINANCE"],
        _ => unreachable!(),
    }
    .map(InstrumentId::from)
}

fn snapshot_order(symbol: &str, order_id: i64, time: i64) -> serde_json::Value {
    let mut row = load_fixture("order_response.json");
    row["symbol"] = json!(symbol);
    row["orderId"] = json!(order_id);
    row["clientOrderId"] = json!(format!("snapshot-{symbol}-{order_id}"));
    row["status"] = json!("FILLED");
    row["origQty"] = json!(if symbol.starts_with("BTCUSD_") {
        "1"
    } else {
        "0.003"
    });
    row["executedQty"] = row["origQty"].clone();
    row["avgPrice"] = json!("7100.5");
    row["time"] = json!(time);
    row["updateTime"] = json!(time);
    row
}

fn snapshot_fill(symbol: &str, order_id: i64, trade_id: i64, time: i64) -> serde_json::Value {
    let mut row = load_fixture("user_trade.json");
    let coin_m = symbol.starts_with("BTCUSD_");
    row["symbol"] = json!(symbol);
    row["orderId"] = json!(order_id);
    row["id"] = json!(trade_id);
    row["time"] = json!(time);
    row["qty"] = json!(if coin_m { "1" } else { "0.003" });
    row["commissionAsset"] = json!(if coin_m { "BTC" } else { "USDT" });
    row
}

#[derive(Clone)]
struct SnapshotFixture {
    symbols: [String; 2],
    fault: SnapshotFault,
    recent: i64,
    requests: CapturedQueries,
    cutoff: Arc<std::sync::OnceLock<i64>>,
    delay: Option<Arc<SnapshotDelay>>,
}

async fn start_mass_status_snapshot_server(
    product: BinanceProductType,
    fault: SnapshotFault,
    delay: Option<Arc<SnapshotDelay>>,
) -> (SocketAddr, CapturedQueries, tokio::task::JoinHandle<()>) {
    let requests = CapturedQueries::default();

    let fixture = SnapshotFixture {
        symbols: snapshot_instruments(product).map(|id| format_binance_symbol(&id)),
        fault,
        recent: get_atomic_clock_realtime().get_time_ns().as_millis() as i64 - 60_000,
        requests: requests.clone(),
        cutoff: Arc::new(std::sync::OnceLock::new()),
        delay,
    };

    let router = create_exec_test_router().layer(middleware::from_fn_with_state(
        fixture,
        handle_mass_status_snapshot,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, requests, server)
}

async fn handle_mass_status_snapshot(
    State(fixture): State<SnapshotFixture>,
    request: Request,
    next: Next,
) -> Response {
    let endpoint = match request.uri().path() {
        "/fapi/v1/openOrders" if fixture.fault == SnapshotFault::ActiveAlgoPromotion => {
            let mut child = snapshot_order(&fixture.symbols[0], 10_001, fixture.recent);
            child["clientOrderId"] = json!("venue-trigger-child");
            child["status"] = json!("PARTIALLY_FILLED");
            child["origQty"] = json!("0.005");
            child["reduceOnly"] = json!(true);
            return json_response(&json!([child]));
        }
        "/fapi/v1/openOrders"
            if fixture.fault == SnapshotFault::MissingActiveAlgoChild
                || fixture.fault.has_finished_algo() =>
        {
            return json_response(&json!([]));
        }
        "/fapi/v1/openAlgoOrders"
            if fixture.fault.has_finished_algo()
                || matches!(
                    fixture.fault,
                    SnapshotFault::ActiveAlgoPromotion | SnapshotFault::MissingActiveAlgoChild
                ) =>
        {
            let mut parent = snapshot_algo_parent(&fixture);
            parent["algoStatus"] = json!(if fixture.fault.has_finished_algo() {
                "FINISHED"
            } else {
                "TRIGGERED"
            });

            if fixture.fault == SnapshotFault::StaleAlgoHistory {
                parent["updateTime"] = json!(fixture.recent);
            }

            parent["actualOrderId"] = json!("10001");
            parent["actualQty"] = json!("0.003");
            return json_response(&json!([parent]));
        }
        "/dapi/v1/exchangeInfo" => return snapshot_coinm_exchange_info(&fixture.symbols[1]),
        "/fapi/v1/openOrders" | "/dapi/v1/openOrders"
            if matches!(
                fixture.fault,
                SnapshotFault::ActiveCollision
                    | SnapshotFault::ActiveClientOrderCollision
                    | SnapshotFault::ReusedClientOrderId
                    | SnapshotFault::HistoricalCollision
                    | SnapshotFault::WrongInstrumentLinkage
            ) =>
        {
            return snapshot_open_orders(&fixture);
        }
        "/fapi/v1/allOrders" | "/dapi/v1/allOrders" => "allOrders",
        "/fapi/v1/allAlgoOrders" => "allAlgoOrders",
        "/fapi/v1/userTrades" | "/dapi/v1/userTrades" => "userTrades",
        _ => return next.run(request).await,
    };

    let Query(query) = Query::<HashMap<String, String>>::try_from_uri(request.uri()).unwrap();
    let end = query
        .get("endTime")
        .map(|value| value.parse::<i64>().unwrap());
    let from_id = query
        .get("fromId")
        .map(|value| value.parse::<i64>().unwrap());
    let order_cursor = query.contains_key("orderId");
    let limit = query["limit"].parse::<usize>().unwrap();
    let symbol = query["symbol"].clone();
    let index = fixture
        .symbols
        .iter()
        .position(|value| value == &symbol)
        .unwrap();
    fixture.requests.lock().push(CapturedQuery {
        path: endpoint,
        query,
    });

    if end.is_some_and(|end| end < fixture.recent) {
        return json_response(&json!([]));
    }

    if endpoint == "allOrders"
        && let Some(end) = end
        && fixture.cutoff.set(end).is_ok()
        && let Some(delay) = &fixture.delay
    {
        delay.requested.notify_one();
        delay.release.notified().await;
    }

    let time = fixture.cutoff.get().copied().unwrap_or(fixture.recent);
    let collision = matches!(
        fixture.fault,
        SnapshotFault::HistoricalCollision
            | SnapshotFault::WrongInstrumentLinkage
            | SnapshotFault::ClosedOrderCollision
            | SnapshotFault::OrphanCollision
    );
    let order_id = 10_001 + if collision { 0 } else { index as i64 };

    let fault = if index == 0 || fixture.fault == SnapshotFault::HistoricalClientOrderCollision {
        Some(fixture.fault)
    } else {
        collision.then_some(SnapshotFault::EarlierCollidingFill)
    };

    match endpoint {
        "allAlgoOrders" if fault == Some(SnapshotFault::StaleAlgoHistory) => {
            json_response(&json!([snapshot_algo_parent(&fixture)]))
        }
        "allAlgoOrders" => snapshot_algo_history(&symbol, order_id, time, fault),
        "allOrders" => {
            let wrong_instrument = fixture.fault == SnapshotFault::OrphanCollision
                || fixture.fault == SnapshotFault::WrongInstrumentLinkage && index == 1;
            snapshot_order_history(
                &symbol,
                order_id,
                time,
                fault,
                wrong_instrument,
                order_cursor,
                limit,
            )
        }
        _ => snapshot_fill_history(
            &symbol,
            order_id,
            20_001 + index as i64,
            time,
            from_id,
            fault,
            limit,
        ),
    }
}

fn snapshot_coinm_exchange_info(symbol: &str) -> Response {
    let mut info = exchange_info_coinm_response();
    let mut second = info["symbols"][0].clone();
    second["symbol"] = json!(symbol);
    second["contractType"] = json!("NEXT_QUARTER");
    second["deliveryDate"] = json!(1_798_156_800_000_i64);
    info["symbols"].as_array_mut().unwrap().push(second);
    json_response(&info)
}

fn snapshot_open_orders(fixture: &SnapshotFixture) -> Response {
    let shared_client_id = fixture.fault == SnapshotFault::ActiveClientOrderCollision;
    let count = if fixture.fault == SnapshotFault::ActiveCollision || shared_client_id {
        2
    } else {
        1
    };

    let orders: Vec<_> = fixture.symbols[..count]
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            let order_id = 10_001 + if shared_client_id { index as i64 } else { 0 };
            let mut row = snapshot_order(symbol, order_id, fixture.recent);
            if shared_client_id {
                row["clientOrderId"] = json!("shared-client-order");
            }

            row["status"] = json!("NEW");
            row["executedQty"] = json!("0");
            row["avgPrice"] = json!("0");
            row
        })
        .collect();

    json_response(&json!(orders))
}

fn snapshot_algo_parent(fixture: &SnapshotFixture) -> serde_json::Value {
    let mut parent = load_fixture("open_algo_orders.json")[0].clone();
    parent["clientAlgoId"] = json!("snapshot-BTCUSDT-10001");
    parent["type"] = json!("STOP");
    parent["price"] = json!("50000.00");
    parent["quantity"] = json!("0.008");
    parent["reduceOnly"] = json!(true);

    if fixture.fault == SnapshotFault::StaleAlgoHistory {
        parent["createTime"] = json!(fixture.recent - 60_000);
        parent["updateTime"] = parent["createTime"].clone();
    }

    parent
}

fn snapshot_algo_history(
    symbol: &str,
    order_id: i64,
    time: i64,
    fault: Option<SnapshotFault>,
) -> Response {
    if fault == Some(SnapshotFault::AlgoSource) {
        return snapshot_history_unavailable();
    }

    if !matches!(
        fault,
        Some(SnapshotFault::MalformedAlgo | SnapshotFault::HistoricalAlgoPromotion)
    ) {
        return json_response(&json!([]));
    }

    let mut row = load_fixture("open_algo_orders.json")[0].clone();
    row["symbol"] = json!(symbol);
    row["algoStatus"] = json!("FINISHED");
    if fault == Some(SnapshotFault::HistoricalAlgoPromotion) {
        row["clientAlgoId"] = json!(format!("snapshot-{symbol}-{order_id}"));
    } else {
        row["side"] = json!("SELL");
    }

    row["actualOrderId"] = json!(order_id.to_string());
    row["quantity"] = json!("0.003");
    row["actualQty"] = json!("0.003");
    row["actualPrice"] = json!("7100.5");
    row["createTime"] = json!(time);
    row["updateTime"] = json!(time);
    json_response(&json!([row]))
}

fn snapshot_malformed_history_page(
    row: serde_json::Value,
    id_field: &str,
    limit: usize,
    fault: SnapshotFault,
) -> Response {
    let mut malformed = row.clone();
    malformed[id_field] = json!(99_001);
    let mut later = malformed.clone();
    if fault == SnapshotFault::ForeignHistoryRows {
        malformed["symbol"] = json!("FOREIGN");
        later["symbol"] = json!("FOREIGN");
        later["time"] = json!(row["time"].as_i64().unwrap() + 1);
    } else {
        malformed["time"] = json!(-1);
        later["time"] = json!(i64::MAX);
    }

    let mut rows = vec![row; limit - 2];
    rows.extend([malformed, later]);
    json_response(&json!(rows))
}

fn snapshot_order_history(
    symbol: &str,
    order_id: i64,
    time: i64,
    fault: Option<SnapshotFault>,
    wrong_instrument: bool,
    order_cursor: bool,
    limit: usize,
) -> Response {
    if wrong_instrument || fault == Some(SnapshotFault::MissingOrder) {
        return json_response(&json!([]));
    }

    if fault == Some(SnapshotFault::OrderSource) {
        return snapshot_history_unavailable();
    }

    if let Some(fault @ (SnapshotFault::ForeignHistoryRows | SnapshotFault::InvalidHistoryTimes)) =
        fault
    {
        if order_cursor {
            return json_response(&json!([snapshot_order(symbol, order_id + 500, time)]));
        }

        return snapshot_malformed_history_page(
            snapshot_order(symbol, order_id, time),
            "orderId",
            limit,
            fault,
        );
    }

    let mut orders = vec![snapshot_order(symbol, order_id, time)];
    if fault.is_some_and(SnapshotFault::has_finished_algo) {
        orders[0]["clientOrderId"] = json!("venue-trigger-child");
        orders[0]["reduceOnly"] = json!(true);
    }

    if fault == Some(SnapshotFault::InvalidAlgoChildQty) {
        orders[0]["origQty"] = json!("0.001");
    }

    if fault == Some(SnapshotFault::HistoricalClientOrderCollision) {
        orders[0]["clientOrderId"] = json!("shared-client-order");
    }

    if fault == Some(SnapshotFault::ReusedClientOrderId) {
        let mut older = snapshot_order(symbol, order_id + 500, time - 1);
        older["clientOrderId"] = orders[0]["clientOrderId"].clone();
        orders.push(older);
    }

    if fault == Some(SnapshotFault::FillPageSource) {
        orders[0]["origQty"] = json!(if symbol.starts_with("BTCUSD_") {
            "1000"
        } else {
            "3.000"
        });
        orders[0]["executedQty"] = orders[0]["origQty"].clone();
    }

    let mut later = snapshot_order(symbol, order_id + 1_000, time);
    later["updateTime"] = json!(time + 1);
    later["origQty"] = json!(["after cutoff"]);
    orders.push(later);

    if fault == Some(SnapshotFault::MalformedOrder) {
        let mut invalid = snapshot_order(symbol, 13_001, time);
        invalid["origQty"] = json!("wrong quantity");
        let mut malformed = snapshot_order(symbol, 13_002, time);
        malformed["origQty"] = json!(["invalid wire quantity"]);
        orders.extend([invalid, malformed]);
    }

    json_response(&json!(orders))
}

fn snapshot_fill_history(
    symbol: &str,
    order_id: i64,
    trade_id: i64,
    time: i64,
    from_id: Option<i64>,
    fault: Option<SnapshotFault>,
    limit: usize,
) -> Response {
    if fault == Some(SnapshotFault::FillSource) {
        return snapshot_history_unavailable();
    }

    if fault == Some(SnapshotFault::FillPageSource) {
        if from_id.is_some() {
            return snapshot_history_unavailable();
        }

        let fills: Vec<_> = (trade_id..trade_id + 1_000)
            .map(|id| snapshot_fill(symbol, order_id, id, time))
            .collect();
        return json_response(&json!(fills));
    }

    if let Some(fault @ (SnapshotFault::ForeignHistoryRows | SnapshotFault::InvalidHistoryTimes)) =
        fault
    {
        if from_id.is_some() {
            return json_response(&json!([snapshot_fill(
                symbol,
                order_id + 500,
                trade_id + 500,
                time
            )]));
        }

        return snapshot_malformed_history_page(
            snapshot_fill(symbol, order_id, trade_id, time),
            "id",
            limit,
            fault,
        );
    }

    let trade_time = time - i64::from(fault == Some(SnapshotFault::EarlierCollidingFill));
    let mut trades = vec![snapshot_fill(symbol, order_id, trade_id, trade_time)];
    let mut later = snapshot_fill(symbol, order_id, trade_id + 1_000, time + 1);
    later["commission"] = json!("after cutoff");
    trades.push(later);

    match fault {
        Some(SnapshotFault::MalformedFill) => {
            let mut invalid = snapshot_fill(symbol, order_id, 23_001, time);
            invalid["qty"] = json!("wrong quantity");
            let mut malformed = snapshot_fill(symbol, order_id, 23_002, time);
            malformed["qty"] = json!(["invalid wire quantity"]);
            trades.extend([invalid, malformed]);
        }
        Some(SnapshotFault::InvalidFillTime) => {
            trades.push(snapshot_fill(symbol, order_id, trade_id + 1, i64::MAX));
        }
        Some(SnapshotFault::ReusedClientOrderId) => {
            trades.push(snapshot_fill(
                symbol,
                order_id + 500,
                trade_id + 500,
                time - 1,
            ));
        }
        Some(SnapshotFault::Commission) => {
            trades[0]["commission"] = json!("999999999999999999999");
        }
        Some(SnapshotFault::CommissionAndMalformedFill) => {
            trades[0]["qty"] = json!(["invalid wire quantity"]);
            trades[0]["commission"] = json!("invalid commission");
        }
        Some(SnapshotFault::CommissionAndMissingSymbol) => {
            trades[0].as_object_mut().unwrap().remove("symbol");
            trades[0]["commission"] = json!("invalid commission");
        }
        Some(SnapshotFault::CommissionAndInvalidTime) => {
            trades[0]["time"] = json!(i64::MAX);
            trades[0]["commission"] = json!("invalid commission");
        }
        _ => {}
    }

    json_response(&json!(trades))
}

fn snapshot_history_unavailable() -> Response {
    command_response(
        CommandResponse::VenueReject {
            code: -1121,
            msg: "History unavailable",
        },
        &json!([]),
    )
}

async fn connect_snapshot_client(
    addr: SocketAddr,
    product: BinanceProductType,
    instruments: &[InstrumentId],
) -> (BinanceFuturesExecutionClient, Rc<RefCell<Cache>>) {
    let provider = BinanceInstrumentProviderConfig {
        load_all: false,
        load_ids: Some(instruments.iter().map(ToString::to_string).collect()),
        ..Default::default()
    };

    connect_snapshot_client_with_provider(addr, product, provider).await
}

async fn connect_snapshot_client_with_provider(
    addr: SocketAddr,
    product: BinanceProductType,
    provider: BinanceInstrumentProviderConfig,
) -> (BinanceFuturesExecutionClient, Rc<RefCell<Cache>>) {
    let (mut client, _rx, cache) = create_test_execution_client_with_config(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product,
        None,
        provider,
        true,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    (client, cache)
}

#[rstest]
#[case::usd_m(BinanceProductType::UsdM)]
#[case::coin_m(BinanceProductType::CoinM)]
#[tokio::test]
async fn test_mass_status_uses_one_history_cutoff(
    #[case] product: BinanceProductType,
    #[values(Some(60), None)] lookback: Option<u64>,
) {
    let instruments = snapshot_instruments(product);
    let delay = Arc::new(SnapshotDelay::default());
    let (addr, requests, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::None, Some(delay.clone())).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let release = async {
        tokio::time::timeout(Duration::from_secs(5), delay.requested.notified())
            .await
            .unwrap();
        let cutoff = requests.lock().last().unwrap().query["endTime"]
            .parse::<u64>()
            .unwrap();
        wait_until_async(
            || async { get_atomic_clock_realtime().get_time_ns().as_millis() > cutoff },
            Duration::from_secs(5),
        )
        .await;
        delay.release.notify_one();
    };

    let (status, ()) = tokio::join!(client.generate_mass_status(lookback), release);
    let status = status.unwrap().unwrap();
    let cutoff = status.ts_init.as_millis();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let requests = requests.lock();

    assert_eq!(status.reports_complete(), lookback.is_some());
    assert_eq!(orders.len(), instruments.len());
    assert_eq!(fills.len(), instruments.len());

    for (index, id) in instruments.into_iter().enumerate() {
        let symbol = format_binance_symbol(&id);
        let order_id = VenueOrderId::new((10_001 + index).to_string());
        let order = &orders[&order_id];
        let trades = &fills[&order_id];
        assert_eq!(order.instrument_id, id);
        assert_eq!(order.ts_last, UnixNanos::from_millis(cutoff));
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].instrument_id, id);
        assert_eq!(trades[0].ts_event, UnixNanos::from_millis(cutoff));
        assert_eq!(
            trades[0].trade_id,
            TradeId::new((20_001 + index).to_string())
        );

        for endpoint in ["allOrders", "allAlgoOrders"] {
            if product == BinanceProductType::CoinM && endpoint == "allAlgoOrders" {
                assert!(requests.iter().all(|request| request.path != endpoint));
                continue;
            }

            let last = requests
                .iter()
                .rfind(|request| request.path == endpoint && request.query["symbol"] == symbol)
                .unwrap();
            assert_eq!(last.query["endTime"], cutoff.to_string());
        }

        let fills: Vec<_> = requests
            .iter()
            .filter(|request| request.path == "userTrades" && request.query["symbol"] == symbol)
            .collect();
        assert_eq!(fills.len(), 1);

        if lookback.is_some() {
            assert_eq!(fills[0].query["endTime"], cutoff.to_string());
            assert_eq!(
                fills[0].query["startTime"],
                status.lookback_start().unwrap().as_millis().to_string()
            );
            assert!(!fills[0].query.contains_key("fromId"));
        } else {
            assert_eq!(fills[0].query["fromId"], "0");
            assert!(!fills[0].query.contains_key("startTime"));
            assert!(!fills[0].query.contains_key("endTime"));
        }
    }

    server.abort();
}

#[rstest]
#[case::missing_order(SnapshotFault::MissingOrder, false, 1)]
#[case::bad_order(SnapshotFault::MalformedOrder, true, 1)]
#[case::bad_fill(SnapshotFault::MalformedFill, true, 1)]
#[case::order_source(SnapshotFault::OrderSource, false, 1)]
#[case::fill_source(SnapshotFault::FillSource, true, 0)]
#[case::fill_cursor_source(SnapshotFault::FillPageSource, true, 1_000)]
#[case::invalid_fill_time(SnapshotFault::InvalidFillTime, true, 1)]
#[tokio::test]
async fn test_mass_status_preserves_partial_history(
    #[case] fault: SnapshotFault,
    #[case] first_order: bool,
    #[case] first_fill_count: i64,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _requests, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let first = VenueOrderId::from("10001");
    let second = VenueOrderId::from("10002");

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 1 + usize::from(first_order));
    assert_eq!(
        orders.get(&first).map(|row| row.instrument_id),
        first_order.then_some(instruments[0])
    );
    assert_eq!(orders[&second].instrument_id, instruments[1]);
    assert_eq!(orders[&second].order_status, OrderStatus::Filled);
    assert_eq!(fills.len(), 1 + usize::from(first_fill_count > 0));
    assert_eq!(
        fills
            .get(&first)
            .map(|rows| rows.iter().map(|row| row.trade_id).collect::<Vec<_>>()),
        (first_fill_count > 0).then(|| {
            (20_001..20_001 + first_fill_count)
                .map(|id| TradeId::new(id.to_string()))
                .collect::<Vec<_>>()
        }),
    );
    assert_eq!(fills[&second].len(), 1);
    assert_eq!(fills[&second][0].instrument_id, instruments[1]);
    assert_eq!(fills[&second][0].trade_id, TradeId::from("20002"));

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_preserves_history_when_algo_source_fails() {
    let product = BinanceProductType::UsdM;
    let instruments = snapshot_instruments(product);
    let (addr, requests, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::AlgoSource, None).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 2);
    assert_eq!(fills.len(), 2);

    for (id, symbol, trade) in [
        ("10001", instruments[0], "20001"),
        ("10002", instruments[1], "20002"),
    ] {
        let id = VenueOrderId::from(id);
        assert_eq!(orders[&id].instrument_id, symbol);
        assert_eq!(orders[&id].order_status, OrderStatus::Filled);
        assert_eq!(fills[&id].len(), 1);
        assert_eq!(fills[&id][0].instrument_id, symbol);
        assert_eq!(fills[&id][0].trade_id, TradeId::from(trade));
    }

    assert_eq!(
        requests
            .lock()
            .iter()
            .filter(|request| request.path == "allAlgoOrders")
            .count(),
        2
    );

    server.abort();
}

#[tokio::test]
async fn test_generate_fill_reports_rejects_foreign_symbol() {
    let product = BinanceProductType::UsdM;
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::ForeignHistoryRows, None).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let command = GenerateFillReports::new(
        nautilus_core::UUID4::new(),
        get_atomic_clock_realtime().get_time_ns(),
        Some(instruments[0]),
        Some(VenueOrderId::from("10001")),
        Some(
            get_atomic_clock_realtime()
                .get_time_ns()
                .saturating_sub(DurationNanos::from_secs(120)),
        ),
        None,
        None,
        None,
        None,
    );

    let err = client.generate_fill_reports(command).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Binance Futures fill history returned an unexpected symbol for BTCUSDT"
    );
    server.abort();
}

#[rstest]
#[case::foreign_symbol(SnapshotFault::ForeignHistoryRows)]
#[case::invalid_time(SnapshotFault::InvalidHistoryTimes)]
#[tokio::test]
async fn test_mass_status_malformed_rows_do_not_control_history_pagination(
    #[case] fault: SnapshotFault,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, requests, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    let cursors: Vec<_> = requests
        .lock()
        .iter()
        .filter_map(|request| {
            request
                .query
                .get("orderId")
                .or_else(|| request.query.get("fromId"))
                .map(|id| (request.path, id.clone()))
        })
        .collect();

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 3);
    assert_eq!(fills.len(), 3);
    assert_eq!(
        cursors,
        [
            ("allOrders", "10002".to_string()),
            ("userTrades", "20002".to_string())
        ]
    );

    for (id, symbol, trade) in [
        ("10001", instruments[0], "20001"),
        ("10002", instruments[1], "20002"),
        ("10501", instruments[0], "20501"),
    ] {
        let id = VenueOrderId::from(id);
        assert_eq!(orders[&id].instrument_id, symbol);
        assert_eq!(orders[&id].order_status, OrderStatus::Filled);
        assert_eq!(fills[&id].len(), 1);
        assert_eq!(fills[&id][0].instrument_id, symbol);
        assert_eq!(fills[&id][0].trade_id, TradeId::from(trade));
    }

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_uses_retained_order_linkage(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _requests, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::MissingOrder, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let order_id = VenueOrderId::from("10001");
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[0],
        ClientOrderId::from("retained"),
        test_strategy_id(),
        OrderSide::Buy,
        order_id,
        false,
    );

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(status.reports_complete());
    assert_eq!(status.order_reports().len(), 1);
    assert_eq!(
        status.fill_reports()[&order_id][0].instrument_id,
        instruments[0]
    );

    server.abort();
}

#[tokio::test]
async fn test_mass_status_preserves_regular_history_when_algo_enrichment_conflicts() {
    let product = BinanceProductType::UsdM;
    let instruments = snapshot_instruments(product);
    let (addr, _requests, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::MalformedAlgo, None).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let id = VenueOrderId::from("10001");

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[&id].instrument_id, instruments[0]);
    assert_eq!(orders[&id].order_status, OrderStatus::Filled);
    assert_eq!(orders[&id].order_side, Some(OrderSide::Buy));
    assert_eq!(orders[&id].order_type, OrderType::Limit);
    assert_eq!(fills[&id][0].trade_id, TradeId::from("20001"));

    server.abort();
}

#[rstest]
#[case::wrong_instrument(SnapshotFault::WrongInstrumentLinkage)]
#[case::historical_collision(SnapshotFault::HistoricalCollision)]
#[tokio::test]
async fn test_mass_status_uses_instrument_in_order_linkage(
    #[case] fault: SnapshotFault,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _requests, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let ts = UnixNanos::default();

    let instrument = match product {
        BinanceProductType::UsdM => {
            let info: BinanceFuturesUsdExchangeInfo =
                serde_json::from_value(exchange_info_response()).unwrap();
            parse_usdm_instrument(&info.symbols[0], ts, ts).unwrap()
        }
        BinanceProductType::CoinM => {
            let info: BinanceFuturesCoinExchangeInfo =
                serde_json::from_value(exchange_info_coinm_response()).unwrap();
            parse_coinm_instrument(&info.symbols[0], ts, ts).unwrap()
        }
        _ => unreachable!(),
    };

    assert_eq!(instrument.id(), instruments[0]);
    cache.borrow_mut().add_instrument(instrument).unwrap();
    let shared = VenueOrderId::from("10001");
    let client_order_id = ClientOrderId::from(format!(
        "snapshot-{}-{shared}",
        format_binance_symbol(&instruments[0])
    ));
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[0],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        shared,
        true,
    );

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let (mut manager, engine) =
        super::super::execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    manager
        .try_reconcile_execution_mass_status(&status, &engine)
        .unwrap();
    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();

    assert_eq!(order.trade_ids(), [&TradeId::from("20001")]);
    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[&shared].instrument_id, instruments[0]);
    assert_eq!(orders[&shared].order_status, OrderStatus::Accepted);
    assert_eq!(
        fills[&shared]
            .iter()
            .map(|fill| fill.instrument_id)
            .collect::<Vec<_>>(),
        [instruments[0]],
    );

    server.abort();
}

#[rstest]
#[case::bare_alias(false)]
#[case::explicit_client_id(true)]
#[tokio::test]
async fn test_mass_status_rejects_an_incompatible_cached_active_order(
    #[case] explicit: bool,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::WrongInstrumentLinkage, None)
            .await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;

    let client_order_id = if explicit {
        ClientOrderId::from(format!(
            "snapshot-{}-10001",
            format_binance_symbol(&instruments[0])
        ))
    } else {
        ClientOrderId::from("different-order")
    };

    let cached_venue_id = VenueOrderId::from(if explicit { "9999" } else { "10001" });
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[1],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        cached_venue_id,
        true,
    );

    let error = client.generate_mass_status(Some(60)).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Binance Futures active order 10001 for {} conflicts with cached order",
            instruments[0]
        )
    );
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_prefers_a_matching_client_order_id_to_the_cached_venue_alias(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::WrongInstrumentLinkage, None)
            .await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let client_order_id = ClientOrderId::from(format!(
        "snapshot-{}-10001",
        format_binance_symbol(&instruments[0])
    ));
    let shared = VenueOrderId::from("10001");
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[0],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        VenueOrderId::from("9999"),
        true,
    );
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[1],
        ClientOrderId::from("different-order"),
        test_strategy_id(),
        OrderSide::Buy,
        shared,
        true,
    );

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[&shared].client_order_id, Some(client_order_id));
    assert_eq!(orders[&shared].instrument_id, instruments[0]);
    assert_eq!(fills[&shared].len(), 1);
    assert_eq!(fills[&shared][0].trade_id, TradeId::from("20001"));

    server.abort();
}

#[rstest]
#[case::unrelated_history(SnapshotFault::None, "10002", false)]
#[case::compatible_collision(SnapshotFault::ClosedOrderCollision, "10001", false)]
#[case::explicit_cached_order(SnapshotFault::None, "10002", true)]
#[case::cached_orphan(SnapshotFault::MissingOrder, "10002", false)]
#[tokio::test]
async fn test_mass_status_withholds_history_that_would_bind_to_a_different_cached_instrument(
    #[case] fault: SnapshotFault,
    #[case] retained_id: &str,
    #[case] explicit: bool,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;

    let client_order_id = if explicit {
        ClientOrderId::from(format!(
            "snapshot-{}-10001",
            format_binance_symbol(&instruments[0])
        ))
    } else {
        ClientOrderId::from("different-order")
    };

    let cached_venue_id = VenueOrderId::from(if explicit { "9999" } else { "10001" });
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[1],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        cached_venue_id,
        false,
    );

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let id = VenueOrderId::from(retained_id);

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[&id].instrument_id, instruments[1]);
    assert_eq!(orders[&id].order_status, OrderStatus::Filled);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&id].len(), 1);
    assert_eq!(fills[&id][0].instrument_id, instruments[1]);
    assert_eq!(fills[&id][0].trade_id, TradeId::from("20002"));

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_withholds_mixed_instrument_orphans_with_a_shared_venue_id(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::OrphanCollision, None).await;
    let (client, _) = connect_snapshot_client(addr, product, &instruments).await;

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(!status.reports_complete());
    assert!(status.order_reports().is_empty());
    assert!(status.fill_reports().is_empty());

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_withholds_history_with_a_conflicting_client_order_id(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) = start_mass_status_snapshot_server(
        product,
        SnapshotFault::HistoricalClientOrderCollision,
        None,
    )
    .await;
    let (client, _) = connect_snapshot_client(addr, product, &instruments).await;

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let id = VenueOrderId::from("10001");

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[&id].instrument_id, instruments[0]);
    assert_eq!(
        orders[&id].client_order_id,
        Some(ClientOrderId::from("shared-client-order"))
    );
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&id].len(), 1);
    assert_eq!(fills[&id][0].trade_id, TradeId::from("20001"));

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_keeps_active_order_when_a_closed_order_reused_its_client_id(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
    #[values(false, true)] persisted_alias: bool,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::ReusedClientOrderId, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let current = VenueOrderId::from("10001");
    let old = VenueOrderId::from("10501");

    if persisted_alias {
        let client_order_id = ClientOrderId::from(format!(
            "snapshot-{}-{current}",
            format_binance_symbol(&instruments[0]),
        ));
        add_accepted_limit_order_to_cache(
            &cache,
            instruments[0],
            client_order_id,
            test_strategy_id(),
            OrderSide::Buy,
            old,
            true,
        );
        update_cached_venue_order_id(&cache, instruments[0], client_order_id, current);
    }

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let unrelated = VenueOrderId::from("10002");

    assert_eq!(status.reports_complete(), persisted_alias);
    assert_eq!(orders.len(), 2 + usize::from(persisted_alias));
    assert_eq!(
        orders.get(&old).map(|order| order.order_status),
        persisted_alias.then_some(OrderStatus::Filled)
    );
    assert_eq!(orders[&current].order_status, OrderStatus::Accepted);
    assert_eq!(orders[&unrelated].instrument_id, instruments[1]);
    assert_eq!(fills.len(), 2 + usize::from(persisted_alias));
    assert_eq!(
        fills.get(&old).map(|rows| rows[0].trade_id),
        persisted_alias.then_some(TradeId::from("20501"))
    );
    assert_eq!(fills[&current].len(), 1);
    assert_eq!(fills[&current][0].trade_id, TradeId::from("20001"));
    assert_eq!(fills[&unrelated].len(), 1);
    assert_eq!(fills[&unrelated][0].trade_id, TradeId::from("20002"));

    server.abort();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedAliasEvidence {
    Absent,
    Index,
    Event,
}

#[rstest]
#[case::absent(SnapshotFault::None, CachedAliasEvidence::Absent)]
#[case::stale_index(SnapshotFault::None, CachedAliasEvidence::Index)]
#[case::stale_orphan_index(SnapshotFault::MissingOrder, CachedAliasEvidence::Index)]
#[case::persisted_history(SnapshotFault::None, CachedAliasEvidence::Event)]
#[case::persisted_orphan_history(SnapshotFault::MissingOrder, CachedAliasEvidence::Event)]
#[tokio::test]
async fn test_mass_status_requires_evidence_for_cached_historical_venue_ids(
    #[case] fault: SnapshotFault,
    #[case] evidence: CachedAliasEvidence,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let old = VenueOrderId::from("10001");
    let current = VenueOrderId::from("99001");
    let client_order_id = ClientOrderId::from(format!(
        "snapshot-{}-{old}",
        format_binance_symbol(&instruments[0])
    ));
    let persisted = evidence == CachedAliasEvidence::Event;
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[0],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        if persisted { old } else { current },
        true,
    );

    match evidence {
        CachedAliasEvidence::Absent => {}
        CachedAliasEvidence::Index => cache
            .borrow_mut()
            .index_venue_order_id(&client_order_id, &old)
            .unwrap(),
        CachedAliasEvidence::Event => {
            update_cached_venue_order_id(&cache, instruments[0], client_order_id, current);
        }
    }

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let unrelated = VenueOrderId::from("10002");
    let expected_history = persisted && fault == SnapshotFault::None;

    assert_eq!(status.reports_complete(), persisted);
    assert_eq!(orders.len(), 1 + usize::from(expected_history));
    assert_eq!(orders.contains_key(&old), expected_history);
    assert_eq!(orders[&unrelated].instrument_id, instruments[1]);
    assert_eq!(fills.len(), 1 + usize::from(persisted));
    assert_eq!(
        fills.get(&old).map(|rows| rows[0].trade_id),
        persisted.then_some(TradeId::from("20001"))
    );
    assert_eq!(fills[&unrelated][0].trade_id, TradeId::from("20002"));

    server.abort();
}

fn update_cached_venue_order_id(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) {
    let event = OrderUpdated::new(
        test_trader_id(),
        test_strategy_id(),
        instrument_id,
        client_order_id,
        Quantity::from("0.001"),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        true,
        Some(venue_order_id),
        Some(AccountId::from("BINANCE-001")),
        None,
        None,
        None,
        false,
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Updated(event))
        .unwrap();
}

#[tokio::test]
async fn test_open_conditional_fill_requires_matching_child() {
    let product = BinanceProductType::UsdM;
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::MissingActiveAlgoChild, None)
            .await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let cmd = GenerateOrderStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        true,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let startup = client.generate_mass_status(Some(60)).await.unwrap_err();
    let periodic = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();
    let expected = "Binance Futures reduce-only fill has no matching-engine quantity";
    assert_eq!(startup.to_string(), expected);
    assert_eq!(periodic.to_string(), expected);
    server.abort();
}

#[rstest]
#[case::open(
    SnapshotFault::ActiveAlgoPromotion,
    Some((OrderStatus::PartiallyFilled, "0.005"))
)]
#[case::finished(SnapshotFault::FinishedAlgoPromotion, Some((OrderStatus::Filled, "0.003")))]
#[case::stale_history(SnapshotFault::StaleAlgoHistory, Some((OrderStatus::Filled, "0.003")))]
#[case::invalid_qty(SnapshotFault::InvalidAlgoChildQty, None)]
#[tokio::test]
async fn test_mass_status_preserves_open_conditional_order_identity(
    #[case] fault: SnapshotFault,
    #[case] expected: Option<(OrderStatus, &str)>,
) {
    let product = BinanceProductType::UsdM;
    let instruments = snapshot_instruments(product);
    let (addr, _, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let child = VenueOrderId::from("10001");
    let cid = ClientOrderId::from("snapshot-BTCUSDT-10001");
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instruments[0])
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.008"))
        .price(Price::from("50000.00"))
        .trigger_price(Price::from("45000.00"))
        .reduce_only(true)
        .build();
    accept_cached_order(&cache, &order, VenueOrderId::from("123456789"), true);

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    let Some((expected_status, expected_quantity)) = expected else {
        let other = VenueOrderId::from("10002");
        assert!(!status.reports_complete());
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[&other].instrument_id, instruments[1]);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[&other].len(), 1);
        assert_eq!(fills[&other][0].trade_id, TradeId::from("20002"));
        server.abort();
        return;
    };

    if expected_status == OrderStatus::Filled {
        assert!(status.reports_complete());
    }

    let report = &orders[&child];
    assert_eq!(orders.len(), 2);
    assert_eq!(report.client_order_id, Some(cid));
    assert_eq!(report.venue_order_id, child);
    assert_eq!(report.order_type, OrderType::StopLimit);
    assert_eq!(report.order_status, expected_status);
    assert_eq!(report.quantity, Quantity::from(expected_quantity));
    assert_eq!(report.filled_qty, Quantity::from("0.003"));
    assert!(report.reduce_only);
    assert_eq!(fills[&child][0].trade_id, TradeId::from("20001"));
    server.abort();
}

#[tokio::test]
async fn test_mass_status_preserves_a_proven_algo_promotion_from_a_cached_parent() {
    let product = BinanceProductType::UsdM;
    let instruments = snapshot_instruments(product);
    let (addr, _, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::HistoricalAlgoPromotion, None)
            .await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let actual = VenueOrderId::from("10001");
    let client_order_id = ClientOrderId::from(format!(
        "snapshot-{}-{actual}",
        format_binance_symbol(&instruments[0])
    ));
    add_accepted_stop_market_order_to_cache(
        &cache,
        instruments[0],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        VenueOrderId::from("123456789"),
    );

    let status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    assert!(status.reports_complete());
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[&actual].client_order_id, Some(client_order_id));
    assert_eq!(orders[&actual].order_status, OrderStatus::Filled);
    assert_eq!(orders[&actual].order_type, OrderType::StopMarket);
    assert_eq!(fills[&actual].len(), 1);
    assert_eq!(fills[&actual][0].trade_id, TradeId::from("20001"));

    server.abort();
}

#[rstest]
#[case::active(SnapshotFault::WrongInstrumentLinkage)]
#[case::historical(SnapshotFault::None)]
#[case::orphan(SnapshotFault::MissingOrder)]
#[tokio::test]
async fn test_mass_status_respects_cached_order_origins(
    #[case] fault: SnapshotFault,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, _, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;
    let client_order_id = ClientOrderId::from(format!(
        "snapshot-{}-10001",
        format_binance_symbol(&instruments[0])
    ));
    let alias = ClientOrderId::from("other-origin");
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[0],
        client_order_id,
        test_strategy_id(),
        OrderSide::Buy,
        VenueOrderId::from("9999"),
        false,
    );
    add_accepted_limit_order_to_cache(
        &cache,
        instruments[0],
        alias,
        test_strategy_id(),
        OrderSide::Buy,
        VenueOrderId::from("10001"),
        false,
    );
    let order = cache.borrow().order_owned(&alias).unwrap();
    cache
        .borrow_mut()
        .add_order(order, None, Some(ClientId::from("BINANCE-OTHER")), true)
        .unwrap();

    let result = client.generate_mass_status(Some(60)).await;

    if fault == SnapshotFault::WrongInstrumentLinkage {
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Binance Futures active order 10001 for {} conflicts with cached order",
                instruments[0]
            )
        );
    } else {
        let status = result.unwrap().unwrap();
        let (mut manager, engine) =
            super::super::execution_reconciliation(cache, test_trader_id(), Box::new(client));
        manager
            .try_reconcile_execution_mass_status(&status, &engine)
            .unwrap();
        let orders = status.order_reports();
        let fills = status.fill_reports();
        let id = VenueOrderId::from("10002");

        assert!(!status.reports_complete());
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[&id].instrument_id, instruments[1]);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[&id].len(), 1);
        assert_eq!(fills[&id][0].trade_id, TradeId::from("20002"));
    }

    server.abort();
}

#[rstest]
#[case::venue_order_id(SnapshotFault::ActiveCollision)]
#[case::client_order_id(SnapshotFault::ActiveClientOrderCollision)]
#[tokio::test]
async fn test_mass_status_fails_on_active_order_collision(
    #[case] fault: SnapshotFault,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, requests, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, _cache) = connect_snapshot_client(addr, product, &instruments).await;

    let error = client.generate_mass_status(Some(60)).await.unwrap_err();

    if fault == SnapshotFault::ActiveCollision {
        assert_eq!(
            error.to_string(),
            "Binance Futures active order 10001 is shared by multiple instruments"
        );
        assert!(requests.lock().is_empty());
    } else {
        assert_eq!(
            error.to_string(),
            format!(
                "Binance Futures active order 10002 for {} shares a client order ID with another order",
                instruments[1]
            )
        );
    }

    server.abort();
}

#[rstest]
#[case::unrepresentable_money(SnapshotFault::Commission, false)]
#[case::commission_on_malformed_fill(SnapshotFault::CommissionAndMalformedFill, false)]
#[case::commission_on_missing_symbol(SnapshotFault::CommissionAndMissingSymbol, false)]
#[case::commission_on_invalid_time(SnapshotFault::CommissionAndInvalidTime, false)]
#[case::commission_on_conflicting_history(SnapshotFault::Commission, true)]
#[tokio::test]
async fn test_mass_status_fails_on_required_commission(
    #[case] fault: SnapshotFault,
    #[case] conflicting_history: bool,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);
    let (addr, requests, server) = start_mass_status_snapshot_server(product, fault, None).await;
    let (client, cache) = connect_snapshot_client(addr, product, &instruments).await;

    if conflicting_history {
        add_accepted_limit_order_to_cache(
            &cache,
            instruments[1],
            ClientOrderId::from("different-order"),
            test_strategy_id(),
            OrderSide::Buy,
            VenueOrderId::from("10001"),
            false,
        );
    }

    let error = client.generate_mass_status(Some(60)).await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("invalid Binance Futures fill commission:")
    );

    if fault == SnapshotFault::Commission {
        let end = requests
            .lock()
            .iter()
            .find(|request| request.path == "userTrades")
            .unwrap()
            .query["endTime"]
            .parse::<u64>()
            .map(UnixNanos::from_millis)
            .unwrap();

        let command = GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            end,
            Some(instruments[0]),
            None,
            Some(end - DurationNanos::from_secs(60)),
            Some(end),
            None,
            None,
            None,
        );

        let direct = client
            .generate_fill_reports(command.clone())
            .await
            .unwrap_err();
        let worker = run_report_task(client.generate_fill_reports_task(&command).unwrap())
            .await
            .unwrap_err();

        assert_eq!(direct.to_string(), error.to_string());
        assert_eq!(worker.to_string(), error.to_string());
    }

    server.abort();
}

#[rstest]
#[case::load_ids(false)]
#[case::symbol_filter(true)]
#[tokio::test]
async fn test_fill_reports_distinguish_excluded_and_unresolved_instruments(
    #[case] symbol_filter: bool,
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product: BinanceProductType,
) {
    let instruments = snapshot_instruments(product);

    let [missing, excluded_missing] = if product == BinanceProductType::UsdM {
        ["UNKNOWN-PERP.BINANCE", "OMITTED-PERP.BINANCE"]
    } else {
        ["UNKNOWNUSD_PERP.BINANCE", "OMITTEDUSD_PERP.BINANCE"]
    }
    .map(InstrumentId::from);

    let spot = InstrumentId::from("ETHUSDT.BINANCE");
    let selected = [instruments[0], missing, spot];
    let (addr, requests, server) =
        start_mass_status_snapshot_server(product, SnapshotFault::None, None).await;

    let (client, _cache) = if symbol_filter {
        let provider = BinanceInstrumentProviderConfig {
            filters: HashMap::from([(
                "symbols".to_string(),
                json!(selected.map(|id| format_binance_symbol(&id))),
            )]),
            ..Default::default()
        };

        connect_snapshot_client_with_provider(addr, product, provider).await
    } else {
        connect_snapshot_client(addr, product, &selected).await
    };

    let command = |instrument| {
        GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            get_atomic_clock_realtime().get_time_ns(),
            Some(instrument),
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    for instrument in [instruments[1], spot, excluded_missing] {
        let excluded = command(instrument);
        let direct = client
            .generate_fill_reports(excluded.clone())
            .await
            .unwrap();
        let worker = run_report_task(client.generate_fill_reports_task(&excluded).unwrap())
            .await
            .unwrap();
        assert!(direct.is_empty());
        assert!(worker.is_empty());
    }

    let unresolved = command(missing);
    let direct_error = client
        .generate_fill_reports(unresolved.clone())
        .await
        .unwrap_err();
    let worker_error = run_report_task(client.generate_fill_reports_task(&unresolved).unwrap())
        .await
        .unwrap_err();

    assert_eq!(
        direct_error.to_string(),
        format!("Binance Futures fill report request has unresolved instrument {missing}")
    );
    assert_eq!(worker_error.to_string(), direct_error.to_string());
    assert!(requests.lock().is_empty());

    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_rejects_overflowing_lookback() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (client, _rx, _cache) = create_test_execution_client(base_url_http, base_url_ws);

    let error = client
        .generate_mass_status(Some(307_445_735))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "duration 307445735 minutes exceeds the nanosecond range"
    );
}

#[derive(Clone, Copy, Debug)]
enum FillRangeCoverage {
    WhollyBefore,
    Crossing,
    ExactBoundary,
}

const USER_TRADES_COMPLETE_LOOKBACK_MINS: u64 = 88 * 24 * 60;

#[rstest]
#[case::usdm_unbounded(BinanceProductType::UsdM, false)]
#[case::usdm_bounded(BinanceProductType::UsdM, true)]
#[case::coinm_unbounded(BinanceProductType::CoinM, false)]
#[case::coinm_bounded(BinanceProductType::CoinM, true)]
#[tokio::test]
async fn test_generate_fill_reports_filters_venue_order_id(
    #[case] product_type: BinanceProductType,
    #[case] bounded: bool,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::HedgePositionsWithFills,
    )
    .await;
    let (mut client, _rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    captured_queries.lock().clear();

    let instrument_id = match product_type {
        BinanceProductType::UsdM => test_instrument_id(),
        BinanceProductType::CoinM => InstrumentId::from("BTCUSD_260925.BINANCE"),
        _ => unreachable!(),
    };

    let now = UnixNanos::from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
    );

    let command = GenerateFillReports::new(
        nautilus_core::UUID4::new(),
        now,
        Some(instrument_id),
        Some(VenueOrderId::from("8886775")),
        bounded.then(|| now.saturating_sub(DurationNanos::from_secs(60))),
        bounded.then_some(now),
        None,
        None,
        None,
    );

    let reports = client.generate_fill_reports(command.clone()).await.unwrap();
    let task = client.generate_fill_reports_task(&command).unwrap();
    let mut worker = run_report_task(task).await.unwrap();
    let queries = captured_queries.lock();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("8886775"));
    assert_eq!(reports[0].trade_id, TradeId::from("12345679"));

    for (actual, expected) in worker.iter_mut().zip(&reports) {
        actual.report_id = expected.report_id;
        actual.ts_init = expected.ts_init;
    }

    assert_eq!(worker, reports);
    assert_eq!(queries.len(), 2);

    for query in queries.iter() {
        assert_eq!(query.path, "userTrades");
        assert_eq!(
            query.query.get("orderId").map(String::as_str),
            Some("8886775")
        );
    }

    for key in ["symbol", "startTime", "endTime", "fromId"] {
        assert_eq!(queries[0].query.get(key), queries[1].query.get(key));
    }
}

#[rstest]
#[case::usdm_wholly_before(BinanceProductType::UsdM, FillRangeCoverage::WhollyBefore)]
#[case::usdm_crossing(BinanceProductType::UsdM, FillRangeCoverage::Crossing)]
#[case::usdm_exact_boundary(BinanceProductType::UsdM, FillRangeCoverage::ExactBoundary)]
#[case::coinm_wholly_before(BinanceProductType::CoinM, FillRangeCoverage::WhollyBefore)]
#[case::coinm_crossing(BinanceProductType::CoinM, FillRangeCoverage::Crossing)]
#[case::coinm_exact_boundary(BinanceProductType::CoinM, FillRangeCoverage::ExactBoundary)]
#[tokio::test]
async fn test_generate_fill_reports_enforces_complete_history_boundary(
    #[case] product_type: BinanceProductType,
    #[case] coverage: FillRangeCoverage,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Empty,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) =
        create_test_execution_client_for_product(base_url_http, base_url_ws, product_type);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(USER_TRADES_COMPLETE_LOOKBACK_MINS))
        .await
        .unwrap()
        .unwrap();
    let complete_start = mass_status.lookback_start().unwrap();
    let one_millisecond = DurationNanos::from_millis(1);

    let (start, end) = match coverage {
        FillRangeCoverage::WhollyBefore => (
            complete_start.saturating_sub(one_millisecond * 2),
            complete_start.saturating_sub(one_millisecond),
        ),
        FillRangeCoverage::Crossing => (
            complete_start.saturating_sub(one_millisecond),
            complete_start + one_millisecond,
        ),
        FillRangeCoverage::ExactBoundary => (complete_start, complete_start + one_millisecond),
    };

    let instrument_id = match product_type {
        BinanceProductType::UsdM => test_instrument_id(),
        BinanceProductType::CoinM => InstrumentId::from("BTCUSD_260925.BINANCE"),
        _ => unreachable!(),
    };

    captured_queries.lock().clear();

    let result = client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            mass_status.ts_init,
            Some(instrument_id),
            None,
            Some(start),
            Some(end),
            None,
            None,
            None,
        ))
        .await;

    match coverage {
        FillRangeCoverage::WhollyBefore | FillRangeCoverage::Crossing => {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Binance Futures fill report range is incomplete: start {start} precedes complete-history boundary {complete_start}"
                )
            );
            assert!(
                captured_queries
                    .lock()
                    .iter()
                    .all(|query| query.path != "userTrades")
            );
        }
        FillRangeCoverage::ExactBoundary => {
            assert!(result.unwrap().is_empty());
            let query = wait_for_query(&captured_queries, "userTrades").await;
            assert_eq!(
                query.query["startTime"].parse::<u64>().unwrap(),
                start.as_millis()
            );
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_end_only_range() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Empty,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    captured_queries.lock().clear();

    let result = client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(test_instrument_id()),
            None,
            None,
            Some(UnixNanos::from(1_800_000_000_000_000_000)),
            None,
            None,
            None,
        ))
        .await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "Binance Futures fill report end time requires start time for a complete range"
    );
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "userTrades")
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_stale_command_boundary() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Empty,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    captured_queries.lock().clear();

    let ts_now = UnixNanos::from_millis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
    );
    let ts_init = ts_now.saturating_sub(DurationNanos::from_days(1));
    let start =
        ts_init.saturating_sub(DurationNanos::from_mins(USER_TRADES_COMPLETE_LOOKBACK_MINS));
    let result = client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            ts_init,
            Some(test_instrument_id()),
            None,
            Some(start),
            Some(start + DurationNanos::from_millis(1)),
            None,
            None,
            None,
        ))
        .await;

    assert!(result.unwrap_err().to_string().starts_with(&format!(
        "Binance Futures fill report range is incomplete: start {start} precedes complete-history boundary"
    )));
    assert!(
        captured_queries
            .lock()
            .iter()
            .all(|query| query.path != "userTrades")
    );
}

#[rstest]
#[case(Some(60), false)]
#[case(None, true)]
#[tokio::test]
async fn test_generate_mass_status_paginates_fill_reports(
    #[case] lookback_mins: Option<u64>,
    #[case] maximum_history: bool,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::PaginatedFills,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    let fill_reports: Vec<_> = mass_status.fill_reports().into_values().flatten().collect();
    let fill_queries = wait_for_queries(&captured_queries, "userTrades", 2).await;

    assert_eq!(fill_reports.len(), 1001);
    assert_eq!(fill_reports.first().unwrap().trade_id, TradeId::new("1"));
    assert_eq!(fill_reports.last().unwrap().trade_id, TradeId::new("1001"));
    assert_eq!(
        fill_queries[0].query.get("limit").map(String::as_str),
        Some("1000")
    );

    if maximum_history {
        assert_eq!(
            fill_queries[0].query.get("fromId").map(String::as_str),
            Some("0")
        );
        assert!(!fill_queries[0].query.contains_key("startTime"));
        assert!(!fill_queries[0].query.contains_key("endTime"));
    } else {
        assert!(fill_queries[0].query.contains_key("startTime"));
        assert!(fill_queries[0].query.contains_key("endTime"));
    }
    assert_eq!(
        fill_queries[1].query.get("fromId").map(String::as_str),
        Some("1001")
    );
    assert!(!fill_queries[1].query.contains_key("startTime"));
    assert!(!fill_queries[1].query.contains_key("endTime"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_splits_fill_lookback_into_supported_windows() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let eight_days_mins = 8 * 24 * 60;
    let mass_status = client
        .generate_mass_status(Some(eight_days_mins))
        .await
        .unwrap()
        .unwrap();
    let fill_count = mass_status.fill_reports().into_values().flatten().count();
    let fill_queries = wait_for_queries(&captured_queries, "userTrades", 2).await;
    let first_end = fill_queries[0].query["endTime"].parse::<i64>().unwrap();
    let second_start = fill_queries[1].query["startTime"].parse::<i64>().unwrap();

    assert_eq!(fill_count, 1);
    assert_eq!(second_start, first_end + 1);
    assert_eq!(
        first_end - fill_queries[0].query["startTime"].parse::<i64>().unwrap(),
        7 * 24 * 60 * 60 * 1_000
    );
}

#[rstest]
#[case::crossing(USER_TRADES_COMPLETE_LOOKBACK_MINS + 1, false)]
#[case::exact_boundary(USER_TRADES_COMPLETE_LOOKBACK_MINS, true)]
#[tokio::test]
async fn test_generate_mass_status_exposes_fill_history_coverage(
    #[case] lookback_mins: u64,
    #[case] expected_complete: bool,
) {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Completed,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(lookback_mins))
        .await
        .unwrap()
        .unwrap();
    let complete_start = mass_status
        .ts_init
        .saturating_sub(DurationNanos::from_mins(USER_TRADES_COMPLETE_LOOKBACK_MINS));
    let expected_start = if expected_complete {
        mass_status
            .ts_init
            .saturating_sub(DurationNanos::from_mins(lookback_mins))
    } else {
        complete_start
    };
    let fill_queries: Vec<_> = captured_queries
        .lock()
        .iter()
        .filter(|query| query.path == "userTrades")
        .cloned()
        .collect();

    assert_eq!(mass_status.lookback_start(), Some(expected_start));
    assert_eq!(mass_status.reports_complete(), expected_complete);
    assert!(!fill_queries.is_empty());
    assert_eq!(
        fill_queries[0].query["startTime"].parse::<u64>().unwrap(),
        expected_start.as_millis()
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_uses_maximum_fill_history_by_default() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let fill_count = mass_status.fill_reports().into_values().flatten().count();
    let fill_queries: Vec<_> = captured_queries
        .lock()
        .iter()
        .filter(|query| query.path == "userTrades")
        .cloned()
        .collect();

    assert_eq!(fill_count, 1);
    assert_eq!(fill_queries.len(), 1);
    assert_eq!(
        fill_queries[0].query.get("fromId").map(String::as_str),
        Some("0")
    );
    assert!(!fill_queries[0].query.contains_key("startTime"));
    assert!(!fill_queries[0].query.contains_key("endTime"));
    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_filters_fills_before_report_window() {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::PreBoundaryFill,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(mass_status.fill_reports().is_empty());
    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[case(true, Some("BTCUSDT-PERP.BINANCE-LONG"))]
#[case(false, None)]
#[tokio::test]
async fn test_report_generation_without_instrument_matches_raw_symbol_responses(
    #[case] use_position_ids: bool,
    #[case] expected_fill_position_id: Option<&str>,
) {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::Populated,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client_with_position_ids(
        base_url_http,
        base_url_ws,
        use_position_ids,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();
    add_test_instrument_to_cache(&cache);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(currency_pair_btcusdt()))
        .unwrap();

    let open_orders = GenerateOrderStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        true,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let order_reports = client
        .generate_order_status_reports(&open_orders)
        .await
        .unwrap();

    assert_eq!(order_reports.len(), 2);
    assert!(
        order_reports
            .iter()
            .all(|report| report.instrument_id == test_instrument_id())
    );
    assert_eq!(order_reports[0].venue_position_id, None);
    assert_eq!(order_reports[1].venue_position_id, None);

    let fill_reports = client
        .generate_fill_reports(GenerateFillReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            Some(test_instrument_id()),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    assert_eq!(fill_reports.len(), 1);
    assert_eq!(
        fill_reports[0].venue_position_id,
        expected_fill_position_id.map(PositionId::from),
    );

    let positions = GeneratePositionStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let position_reports = client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();

    assert_eq!(position_reports.len(), 1);
    assert_eq!(position_reports[0].instrument_id, test_instrument_id());
    assert_eq!(position_reports[0].venue_position_id, None);
}

#[rstest]
#[case(
    true,
    Some("BTCUSDT-PERP.BINANCE-LONG"),
    Some("BTCUSDT-PERP.BINANCE-SHORT")
)]
#[case(false, None, None)]
#[tokio::test]
async fn test_position_report_generation_preserves_hedge_legs(
    #[case] use_position_ids: bool,
    #[case] expected_id_long: Option<&str>,
    #[case] expected_id_short: Option<&str>,
) {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::HedgePositions,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client_with_position_ids(
        base_url_http,
        base_url_ws,
        use_position_ids,
    );
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = test_instrument_id();
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let reports = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].account_id, account_id);
    assert_eq!(reports[0].instrument_id, instrument_id);
    assert_eq!(reports[0].position_side, PositionSide::Long);
    assert_eq!(reports[0].quantity, Quantity::from("0.005"));
    assert_eq!(
        reports[0].signed_decimal_qty,
        rust_decimal_macros::dec!(0.005)
    );
    assert_eq!(
        reports[0].venue_position_id,
        expected_id_long.map(PositionId::from),
    );
    assert_eq!(
        reports[0].avg_px_open,
        Some(rust_decimal_macros::dec!(50000.0)),
    );
    assert_eq!(reports[0].ts_last, reports[0].ts_init);

    assert_eq!(reports[1].account_id, account_id);
    assert_eq!(reports[1].instrument_id, instrument_id);
    assert_eq!(reports[1].position_side, PositionSide::Short);
    assert_eq!(reports[1].quantity, Quantity::from("0.002"));
    assert_eq!(
        reports[1].signed_decimal_qty,
        rust_decimal_macros::dec!(-0.002)
    );
    assert_eq!(
        reports[1].venue_position_id,
        expected_id_short.map(PositionId::from),
    );
    assert_eq!(
        reports[1].avg_px_open,
        Some(rust_decimal_macros::dec!(52000.0)),
    );
    assert_eq!(reports[1].ts_last, reports[1].ts_init);
}

#[rstest]
#[case(ReportFixtureMode::HedgePositions, "0.002", 0, 4)]
#[case(ReportFixtureMode::HedgePositionsEqual, "0.005", 0, 4)]
#[case(ReportFixtureMode::HedgePositionsWithFills, "0.002", 2, 4)]
#[case(ReportFixtureMode::HedgePositionsWithPartialFills, "0.002", 2, 8)]
#[tokio::test]
async fn test_startup_reconciliation_preserves_both_hedge_legs(
    #[case] report_fixture_mode: ReportFixtureMode,
    #[case] expected_short_quantity: &str,
    #[case] expected_fill_count: usize,
    #[case] expected_event_count: usize,
    #[values(false, true)] generate_missing_orders: bool,
) {
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        report_fixture_mode,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = test_instrument_id();
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let replay_status = mass_status.clone();

    assert!(mass_status.order_reports().is_empty());
    let mut fill_position_ids: Vec<_> = mass_status
        .fill_reports()
        .into_values()
        .flatten()
        .map(|report| report.venue_position_id.unwrap())
        .collect();
    fill_position_ids.sort();
    assert_eq!(fill_position_ids.len(), expected_fill_count);
    if expected_fill_count > 0 {
        assert_eq!(
            fill_position_ids,
            [
                PositionId::from("BTCUSDT-PERP.BINANCE-LONG"),
                PositionId::from("BTCUSDT-PERP.BINANCE-SHORT"),
            ],
        );
    }
    assert_eq!(mass_status.position_reports()[&instrument_id].len(), 2);

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let config = ExecutionManagerConfig {
        generate_missing_orders,
        ..Default::default()
    };

    let mut manager = ExecutionManager::new(clock.clone(), cache.clone(), config).unwrap();
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    engine.register_oms_type(StrategyId::from("EXTERNAL"), OmsType::Hedging);
    let engine = Rc::new(RefCell::new(engine));

    let result = manager.reconcile_execution_mass_status(&mass_status, &engine);

    let long_position_id = PositionId::from("BTCUSDT-PERP.BINANCE-LONG");
    let short_position_id = PositionId::from("BTCUSDT-PERP.BINANCE-SHORT");
    let long_qty = Quantity::from("0.005");
    let short_qty = Quantity::from(expected_short_quantity);

    if !generate_missing_orders {
        let cache_ref = cache.borrow();

        let expected_unresolved = [
            (long_position_id, long_qty.as_decimal()),
            (short_position_id, -short_qty.as_decimal()),
        ]
        .map(|(position_id, qty)| {
            format!(
                "account={account_id}, instrument={instrument_id}, venue_position_id={:?}, venue_quantity={qty}: generate_missing_orders is disabled",
                Some(position_id),
            )
        });

        assert!(result.events.is_empty());
        assert!(result.external_orders.is_empty());
        assert_eq!(
            cache_ref.orders_total_count(None, None, None, None, None),
            0
        );
        assert!(cache_ref.positions(None, None, None, None, None).is_empty());
        assert_eq!(result.unresolved_positions, expected_unresolved);
        return;
    }

    assert_eq!(result.events.len(), expected_event_count);
    assert!(result.unresolved_positions.is_empty());

    {
        let cache_ref = cache.borrow();
        let long_position = cache_ref.position(&long_position_id).unwrap();
        let short_position = cache_ref.position(&short_position_id).unwrap();

        assert_eq!(cache_ref.positions(None, None, None, None, None).len(), 2);
        assert_eq!(long_position.id, long_position_id);
        assert_eq!(long_position.account_id, account_id);
        assert_eq!(long_position.instrument_id, instrument_id);
        assert_eq!(long_position.side, PositionSide::Long);
        assert_eq!(long_position.quantity, long_qty);
        assert_eq!(long_position.signed_decimal_qty(), long_qty.as_decimal());
        assert_eq!(long_position.avg_px_open, dec!(50000));
        assert_eq!(short_position.id, short_position_id);
        assert_eq!(short_position.account_id, account_id);
        assert_eq!(short_position.instrument_id, instrument_id);
        assert_eq!(short_position.side, PositionSide::Short);
        assert_eq!(short_position.quantity, short_qty);
        assert_eq!(short_position.signed_decimal_qty(), -short_qty.as_decimal());
        assert_eq!(short_position.avg_px_open, dec!(52000));

        if expected_fill_count > 0 {
            assert_eq!(long_position.events[0].trade_id, TradeId::from("12345678"));
            assert_eq!(short_position.events[0].trade_id, TradeId::from("12345679"));
        }
    }

    let replay = manager.reconcile_execution_mass_status(&replay_status, &engine);

    assert!(replay.events.is_empty());
    assert!(replay.unresolved_positions.is_empty());
    assert_eq!(
        cache.borrow().positions(None, None, None, None, None).len(),
        2
    );
}

#[rstest]
#[tokio::test]
async fn test_position_report_task_uses_instrument_update_during_collection() {
    let request_started = Arc::new(tokio::sync::Notify::new());
    let release_response = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&request_started);
    let release = Arc::clone(&release_response);

    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: None,
        report_fixture_mode: ReportFixtureMode::HedgePositions,
        hedge_mode: false,
    })
    .layer(middleware::from_fn(move |request: Request, next: Next| {
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);

        async move {
            if request.uri().path().ends_with("/positionRisk") {
                started.notify_one();
                release.notified().await;
            }

            next.run(request).await
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = test_instrument_id();

    let command = GeneratePositionStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();

    let collection = get_runtime().spawn(task.collection);

    tokio::time::timeout(Duration::from_secs(5), request_started.notified())
        .await
        .unwrap();

    let InstrumentAny::CryptoPerpetual(mut instrument) =
        cache.borrow().instrument(&instrument_id).unwrap().clone()
    else {
        panic!("Expected a Binance perpetual instrument");
    };

    instrument.size_precision = 5;
    instrument.size_increment = Quantity::from("0.00001");
    instrument.ts_init = get_atomic_clock_realtime().get_time_ns();
    client.on_instrument(InstrumentAny::CryptoPerpetual(instrument));
    release_response.notify_one();
    collection.await.unwrap();
    let reports = (task.finish)().unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].quantity, Quantity::from("0.00500"));
    assert_eq!(reports[0].quantity.precision, 5);
    assert_eq!(reports[1].quantity, Quantity::from("0.00200"));
    assert_eq!(reports[1].quantity.precision, 5);
}

#[rstest]
#[tokio::test]
async fn test_position_report_task_matches_inline_and_checks_cache_at_finish() {
    let (addr, _) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::HedgePositions,
    )
    .await;
    let (mut client, _rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    add_test_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let command = GeneratePositionStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let inline = client
        .generate_position_status_reports(&command)
        .await
        .unwrap();
    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();
    let mut worker = run_report_task(task).await.unwrap();
    assert_eq!(inline.len(), 2);

    for (actual, expected) in worker.iter_mut().zip(&inline) {
        assert_eq!(actual.ts_last, actual.ts_init);
        actual.report_id = expected.report_id;
        actual.ts_init = expected.ts_init;
        actual.ts_last = expected.ts_last;
    }

    assert_eq!(worker, inline);

    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();

    get_runtime().spawn(task.collection).await.unwrap();
    add_legacy_hedge_position_to_cache(&cache);
    let worker = (task.finish)().unwrap_err();
    let inline = client
        .generate_position_status_reports(&command)
        .await
        .unwrap_err();

    assert_eq!(
        worker.to_string(),
        "Failed to process 1 Binance Futures position reports"
    );
    assert_eq!(worker.to_string(), inline.to_string());
}

#[rstest]
#[tokio::test]
async fn test_position_report_failures_warn_with_count_and_mass_status_counts_hedge_legs() {
    let logger = capture_position_logs();
    let (addr, _captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses::default(),
        ReportFixtureMode::InvalidPositions,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let provider = BinanceInstrumentProviderConfig {
        load_all: false,
        load_ids: Some(vec![
            "BTCUSDT-PERP.BINANCE".to_string(),
            "ETHUSDT-PERP.BINANCE".to_string(),
        ]),
        ..Default::default()
    };
    let (mut client, _rx, cache) =
        create_test_execution_client_with_provider(base_url_http, base_url_ws, provider);
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = test_instrument_id();
    add_test_account_to_cache(&cache, account_id);
    add_test_instrument_to_cache(&cache);
    add_legacy_hedge_position_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let error = logger
        .scope(client.generate_mass_status(None))
        .await
        .unwrap_err();
    let records = logger.take_records();
    let position_warnings: Vec<_> = records
        .iter()
        .filter(|(level, message)| *level == Level::Warn && message.contains("Futures position"))
        .collect();

    assert_eq!(
        error.to_string(),
        "Failed to process 7 Binance Futures position reports",
    );
    assert_eq!(position_warnings.len(), 7);
    assert!(position_warnings.iter().any(|(_, message)| {
        message.contains(
            "incompatible cached Long position IDs for BTCUSDT-PERP.BINANCE: P-LEGACY-LONG; expected BTCUSDT-PERP.BINANCE-LONG",
        )
    }));
    assert!(position_warnings.iter().any(|(_, message)| {
        message
            == "Failed to create Futures position report for symbol=BTCUSDT: missing position_side"
    }));
    assert!(position_warnings.iter().any(|(_, message)| {
        message.starts_with("Failed to parse Futures position_amt for symbol=BTCUSDT:")
    }));
    assert!(position_warnings.iter().any(|(_, message)| {
        message
            == "Failed to create Futures position report for symbol=ETHUSDT: instrument ETHUSDT-PERP.BINANCE is unresolved"
    }));
    assert!(position_warnings.iter().any(|(_, message)| {
        message
            == "Failed to create Futures position report for symbol=BTCUSDT: unknown position_side"
    }));
    assert!(position_warnings.iter().any(|(_, message)| {
        message
            == "Failed to create Futures position report for symbol=BTCUSDT: invalid entry_price"
    }));
    assert!(position_warnings.iter().any(|(_, message)| {
        message
            == "Failed to create Futures position report for symbol=BTCUSDT: position_side LONG conflicts with negative position_amt"
    }));

    let command = GeneratePositionStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();
    let worker = logger.run_report_task(task).await.unwrap_err();
    let worker_records = logger.take_records();
    let mut worker_warnings: Vec<_> = worker_records
        .iter()
        .filter(|(level, message)| *level == Level::Warn && message.contains("Futures position"))
        .collect();
    let mut inline_warnings = position_warnings;
    worker_warnings.sort_unstable();
    inline_warnings.sort_unstable();

    assert_eq!(worker.to_string(), error.to_string());
    assert_eq!(worker_warnings, inline_warnings);

    let ts_init = UnixNanos::default();
    let mut mass_status = ExecutionMassStatus::new(
        *BINANCE_CLIENT_ID,
        account_id,
        *BINANCE_VENUE,
        ts_init,
        None,
    );
    mass_status.add_position_reports(vec![
        PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.005"),
            ts_init,
            ts_init,
            None,
            Some(PositionId::from("BTCUSDT-PERP.BINANCE-LONG")),
            Some(rust_decimal_macros::dec!(50000.0)),
        ),
        PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Short,
            Quantity::from("0.002"),
            ts_init,
            ts_init,
            None,
            Some(PositionId::from("BTCUSDT-PERP.BINANCE-SHORT")),
            Some(rust_decimal_macros::dec!(52000.0)),
        ),
    ]);
    let count_cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&count_cache, account_id);
    add_test_instrument_to_cache(&count_cache);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        count_cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    let mut engine = ExecutionEngine::new(clock, count_cache, None);
    engine.register_client(Box::new(client)).unwrap();
    engine.register_oms_type(StrategyId::from("EXTERNAL"), OmsType::Hedging);

    let result = POSITION_LOG_CAPTURE.sync_scope(Arc::clone(&logger), || {
        manager.reconcile_execution_mass_status(&mass_status, &Rc::new(RefCell::new(engine)))
    });

    let records = logger.take_records();

    assert_eq!(result.events.len(), 4);
    assert!(records.iter().any(|(level, message)| {
        *level == Level::Info && message == "Received 0 order(s), 0 fill(s), 2 position(s)"
    }));
}

struct PositionLogCapture {
    records: Mutex<Vec<(Level, String)>>,
}

impl PositionLogCapture {
    fn scope<F: Future>(self: &Arc<Self>, future: F) -> impl Future<Output = F::Output> + use<F> {
        POSITION_LOG_CAPTURE.scope(Arc::clone(self), future)
    }

    async fn run_report_task<T>(
        self: &Arc<Self>,
        mut task: ExecutionReportTask<T>,
    ) -> anyhow::Result<T> {
        task.collection = Box::pin(self.scope(task.collection));
        self.scope(run_report_task(task)).await
    }

    fn take_records(&self) -> Vec<(Level, String)> {
        std::mem::take(&mut self.records.lock())
    }
}

struct PositionLogger;

impl Log for PositionLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Info
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let _ = POSITION_LOG_CAPTURE.try_with(|capture| {
                capture
                    .records
                    .lock()
                    .push((record.level(), record.args().to_string()));
            });
        }
    }

    fn flush(&self) {}
}

tokio::task_local! {
    static POSITION_LOG_CAPTURE: Arc<PositionLogCapture>;
}

fn capture_position_logs() -> Arc<PositionLogCapture> {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&PositionLogger).expect("position log capture installs");
        log::set_max_level(LevelFilter::Info);
    });

    Arc::new(PositionLogCapture {
        records: Mutex::new(Vec::new()),
    })
}

fn create_test_execution_client_with_position_ids(
    base_url_http: String,
    base_url_ws: String,
    use_position_ids: bool,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_config(
        base_url_http,
        base_url_ws,
        BinanceProductType::UsdM,
        None,
        BinanceInstrumentProviderConfig::default(),
        use_position_ids,
    )
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_uses_binance_symbol_for_futures_symbol() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .batch_cancel_orders(batch_cancel_order_command(vec![ClientOrderId::new(
            "batch-cancel-symbol-test-001",
        )]))
        .unwrap();

    let captured = wait_for_query(&captured_queries, "batchOrders").await;
    assert_query_symbol(&captured.query);
    assert_eq!(
        captured.query.get("orderIdList").map(String::as_str),
        Some("[12345]")
    );
    assert!(!captured.query.contains_key("batchOrders"));
}

#[rstest]
#[tokio::test]
async fn test_mixed_batch_cancel_splits_id_lists_and_maps_rejections() {
    let (addr, captured_queries) = start_exec_test_server_with_query_capture_and_responses(
        CommandResponses {
            batch_cancel: CommandResponse::BatchPerOrderReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        },
        ReportFixtureMode::Empty,
    )
    .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_id_only = ClientOrderId::new("batch-client-id-001");
    let order_id = ClientOrderId::new("batch-order-id-001");

    client
        .batch_cancel_orders(batch_cancel_order_command_from_cancels(vec![
            cancel_order_command_without_venue_id(client_id_only),
            cancel_order_command(order_id),
        ]))
        .unwrap();

    let captured = wait_for_queries(&captured_queries, "batchOrders", 2).await;
    let order_id_query = &captured[0].query;
    assert_query_symbol(order_id_query);
    assert_eq!(
        order_id_query.get("orderIdList").map(String::as_str),
        Some("[12345]")
    );
    assert!(!order_id_query.contains_key("origClientOrderIdList"));
    assert!(!order_id_query.contains_key("batchOrders"));

    let client_order_id_query = &captured[1].query;
    let expected_client_order_id = format!(
        "[\"{}\"]",
        encode_broker_id(&client_id_only, BINANCE_NAUTILUS_FUTURES_BROKER_ID)
    );
    assert_query_symbol(client_order_id_query);
    assert_eq!(
        client_order_id_query
            .get("origClientOrderIdList")
            .map(String::as_str),
        Some(expected_client_order_id.as_str())
    );
    assert!(!client_order_id_query.contains_key("orderIdList"));
    assert!(!client_order_id_query.contains_key("batchOrders"));

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event))
                if event.client_order_id == order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, order_id);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::from("12345")));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event))
                if event.client_order_id == client_id_only
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, client_id_only);
            assert_eq!(event.venue_order_id, None);
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

async fn connected_client_with_command_responses(
    responses: CommandResponses,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    Arc<AtomicUsize>,
) {
    let (addr, request_count) = start_exec_test_server_with_command_responses(responses).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    (client, rx, cache, request_count)
}

fn add_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    add_limit_order_with_post_only_to_cache(cache, client_order_id, true)
}

fn add_limit_order_with_post_only_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    post_only: bool,
) -> OrderAny {
    add_limit_order_for_instrument_with_post_only_to_cache(
        cache,
        test_instrument_id(),
        client_order_id,
        post_only,
    )
}

fn add_limit_order_for_instrument_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
) -> OrderAny {
    add_limit_order_for_instrument_with_post_only_to_cache(
        cache,
        instrument_id,
        client_order_id,
        true,
    )
}

fn add_limit_order_for_instrument_with_post_only_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    post_only: bool,
) -> OrderAny {
    let order = LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        post_only,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn add_gtd_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    expire_time: UnixNanos,
) -> OrderAny {
    let order = LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtd,
        Some(expire_time),
        false,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );
    let order = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    order
}

fn add_gtd_stop_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    expire_time: UnixNanos,
) -> OrderAny {
    let order = StopLimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        Price::from("56000.00"),
        Price::from("55000.00"),
        TriggerType::MarkPrice,
        TimeInForce::Gtd,
        Some(expire_time),
        false,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );
    let order = OrderAny::StopLimit(order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    order
}

fn valid_gtd_expire_time() -> UnixNanos {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    UnixNanos::from_seconds(now.as_secs() + 1_200)
}

fn add_triggered_stop_market_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    algo_order_id: VenueOrderId,
    actual_order_id: VenueOrderId,
) -> OrderAny {
    let order = StopMarketOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("45000.00"),
        TriggerType::MarkPrice,
        TimeInForce::Gtc,
        None,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let mut order_any = OrderAny::StopMarket(order);
    let account_id = AccountId::from("BINANCE-001");
    let accepted = OrderAccepted::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        algo_order_id,
        account_id,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        true,
        None,
    );
    order_any.apply(OrderEventAny::Accepted(accepted)).unwrap();
    let updated = OrderUpdated::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Quantity::from("0.001"),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        true,
        Some(actual_order_id),
        Some(account_id),
        None,
        Some(Price::from("45000.00")),
        None,
        false,
        None,
    );
    order_any.apply(OrderEventAny::Updated(updated)).unwrap();

    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn add_stop_market_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    order_side: OrderSide,
    reduce_only: bool,
) -> OrderAny {
    let order = StopMarketOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        order_side,
        Quantity::from("0.001"),
        Price::from("45000.00"),
        TriggerType::MarkPrice,
        TimeInForce::Gtc,
        None,
        reduce_only,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::StopMarket(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn close_position_params() -> Params {
    Params::new([("close_position".to_string(), json!(true))].into())
}

fn rpi_params() -> Params {
    Params::new([("rpi".to_string(), json!(true))].into())
}

fn algo_order_query_params() -> Params {
    Params::new(
        [(
            BINANCE_VENUE_ORDER_ID_IS_ALGO_ID_PARAM.to_string(),
            json!(true),
        )]
        .into(),
    )
}

fn add_reduce_only_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    let order = LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        false,
        true,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn add_linked_conditional_orders_to_cache(cache: &Rc<RefCell<Cache>>) -> Vec<OrderAny> {
    let order_list_id = OrderListId::from("OL-FUTURES-OCO");
    let stop_loss_id = ClientOrderId::new("futures-oco-sl");
    let take_profit_id = ClientOrderId::new("futures-oco-tp");

    let stop_loss = OrderAny::StopMarket(StopMarketOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        stop_loss_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        Price::from("49000.00"),
        TriggerType::MarkPrice,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Oco),
        Some(order_list_id),
        Some(vec![take_profit_id]),
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    ));

    let take_profit = OrderAny::MarketIfTouched(MarketIfTouchedOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        take_profit_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        Price::from("55000.00"),
        TriggerType::MarkPrice,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        Some(ContingencyType::Oco),
        Some(order_list_id),
        Some(vec![stop_loss_id]),
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    ));

    let orders = vec![stop_loss, take_profit];
    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    orders
}

fn submit_order_command(order: &OrderAny) -> SubmitOrder {
    submit_order_command_with_params(order, None)
}

fn submit_order_command_with_params(order: &OrderAny, params: Option<Params>) -> SubmitOrder {
    SubmitOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        params,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn submit_order_list_command(orders: &[OrderAny]) -> SubmitOrderList {
    let order_list = OrderList::new(
        OrderListId::from("OL-FUTURES-TEST"),
        orders[0].instrument_id(),
        test_strategy_id(),
        orders.iter().map(|order| order.client_order_id()).collect(),
        UnixNanos::default(),
    );
    let order_inits = orders
        .iter()
        .map(|order| order.init_event().clone())
        .collect();

    SubmitOrderList::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        order_list,
        order_inits,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn cancel_order_command(client_order_id: ClientOrderId) -> CancelOrder {
    CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("12345")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn cancel_order_command_without_venue_id(client_order_id: ClientOrderId) -> CancelOrder {
    CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn modify_order_command(client_order_id: ClientOrderId) -> ModifyOrder {
    ModifyOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.002")),
        Some(Price::from("51000.00")),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn batch_cancel_order_command(client_order_ids: Vec<ClientOrderId>) -> BatchCancelOrders {
    let cancels = client_order_ids
        .into_iter()
        .map(cancel_order_command)
        .collect();

    batch_cancel_order_command_from_cancels(cancels)
}

fn batch_cancel_order_command_from_cancels(cancels: Vec<CancelOrder>) -> BatchCancelOrders {
    BatchCancelOrders::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        cancels,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

async fn wait_for_command_requests(request_count: &AtomicUsize, expected: usize) {
    wait_until_async(
        || async { request_count.load(Ordering::Relaxed) >= expected },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_query(captured_queries: &CapturedQueries, path: &'static str) -> CapturedQuery {
    wait_until_async(
        || {
            let captured_queries = captured_queries.clone();
            async move {
                captured_queries
                    .lock()
                    .iter()
                    .any(|entry| entry.path == path)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    captured_queries
        .lock()
        .iter()
        .find(|entry| entry.path == path)
        .cloned()
        .unwrap()
}

async fn wait_for_queries(
    captured_queries: &CapturedQueries,
    path: &'static str,
    expected: usize,
) -> Vec<CapturedQuery> {
    wait_until_async(
        || {
            let captured_queries = captured_queries.clone();
            async move {
                captured_queries
                    .lock()
                    .iter()
                    .filter(|entry| entry.path == path)
                    .count()
                    >= expected
            }
        },
        Duration::from_secs(5),
    )
    .await;

    captured_queries
        .lock()
        .iter()
        .filter(|entry| entry.path == path)
        .take(expected)
        .cloned()
        .collect()
}

async fn wait_for_ws_trading_method(
    captured_messages: &CapturedWsTradingMessages,
    method: &'static str,
) -> serde_json::Value {
    wait_until_async(
        || {
            let captured_messages = captured_messages.clone();
            async move {
                captured_messages.lock().iter().any(|message| {
                    message.get("method").and_then(|value| value.as_str()) == Some(method)
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    captured_messages
        .lock()
        .iter()
        .find(|message| message.get("method").and_then(|value| value.as_str()) == Some(method))
        .cloned()
        .unwrap()
}

async fn captured_modify_params(
    websocket: bool,
    captured_queries: &CapturedQueries,
    captured_ws_messages: &CapturedWsTradingMessages,
) -> serde_json::Value {
    if websocket {
        let message = wait_for_ws_trading_method(captured_ws_messages, "order.modify").await;
        message["params"].clone()
    } else {
        let request = wait_for_query(captured_queries, "orderModify").await;
        json!(request.query)
    }
}

fn assert_query_symbol(query: &HashMap<String, String>) {
    assert_query_symbol_eq(query, "BTCUSDT", "BTCUSDT-PERP");
}

fn assert_query_symbol_eq(query: &HashMap<String, String>, expected: &str, nautilus_symbol: &str) {
    assert_eq!(query.get("symbol").map(String::as_str), Some(expected));
    assert!(!query.values().any(|value| value.contains(nautilus_symbol)));
}

async fn assert_no_order_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) where
    F: Fn(&OrderEventAny) -> bool,
{
    let unexpected = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let event = rx.recv().await.expect("Execution event channel closed");
            if let ExecutionEvent::Order(order_event) = &event
                && predicate(order_event)
            {
                return event;
            }
        }
    })
    .await;

    if let Ok(event) = unexpected {
        panic!("Unexpected order event: {event:?}");
    }
}

fn test_trader_id() -> TraderId {
    TraderId::from("TESTER-001")
}

fn test_strategy_id() -> StrategyId {
    StrategyId::from("TEST-STRATEGY")
}

fn test_instrument_id() -> InstrumentId {
    InstrumentId::from("BTCUSDT-PERP.BINANCE")
}

#[rstest]
#[tokio::test]
async fn test_submit_usdm_gtd_order_encodes_expiry_over_ws() {
    let (addr, captured_ws_trading_messages) =
        start_exec_test_server_with_ws_trading_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) = registry.scope(|| {
        create_test_execution_client_with_ws_trading(
            base_url_http,
            base_url_ws,
            base_url_ws_trading,
        )
    });
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let endpoint = ustr::Ustr::from("binance-futures-trading");
    let mut connected = None;
    wait_until_async(
        || {
            while let Ok(event) = system_rx.try_recv() {
                let SystemEvent::SocketState(change) = event;
                if change.endpoint == endpoint && change.state == SocketState::Connected {
                    connected = Some(change);
                }
            }
            let done = connected.is_some();
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    let expire_time = valid_gtd_expire_time();
    let order =
        add_gtd_limit_order_to_cache(&cache, ClientOrderId::new("gtd-ws-test-001"), expire_time);
    client.submit_order(submit_order_command(&order)).unwrap();

    let message = wait_for_ws_trading_method(&captured_ws_trading_messages, "order.place").await;
    let params = message.get("params").unwrap();

    assert_eq!(
        params.get("timeInForce").and_then(|value| value.as_str()),
        Some("GTD"),
    );
    assert_eq!(
        params.get("goodTillDate").and_then(|value| value.as_i64()),
        Some(expire_time.as_millis() as i64),
    );

    let change = connected.unwrap();
    let handle = registry.handle(*BINANCE_CLIENT_ID, endpoint).unwrap();
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let change = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let SystemEvent::SocketState(change) = system_rx.recv().await.unwrap();
            if change.endpoint == endpoint && change.state == SocketState::Disconnected {
                break change;
            }
        }
    })
    .await
    .expect("timed out waiting for trading socket disconnect");
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));

    client.disconnect().await.unwrap();
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_ws_uses_binance_symbol_for_futures_symbol() {
    let (addr, captured_ws_trading_messages) =
        start_exec_test_server_with_ws_trading_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");

    let (mut client, _rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("cancel-ws-symbol-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let cancel_cmd = CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("not-a-number")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(cancel_cmd).unwrap();

    let message = wait_for_ws_trading_method(&captured_ws_trading_messages, "order.cancel").await;
    let params = message.get("params").unwrap();
    assert_eq!(
        params.get("symbol").and_then(|value| value.as_str()),
        Some("BTCUSDT")
    );
    assert!(!params.as_object().unwrap().values().any(|value| {
        value
            .as_str()
            .is_some_and(|text| text.contains("BTCUSDT-PERP"))
    }));
}

#[rstest]
#[case::one_way(false, None, Some(true))]
#[case::hedge(true, Some("LONG"), None)]
#[tokio::test]
async fn test_submit_order_ws_reduce_only_respects_position_mode(
    #[case] hedge_mode: bool,
    #[case] expected_position_side: Option<&'static str>,
    #[case] expected_reduce_only: Option<bool>,
) {
    let (addr, captured_ws_trading_messages) =
        start_exec_test_server_with_ws_trading_capture_and_hedge_mode(
            hedge_mode,
            CommandResponses::default(),
        )
        .await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");

    let (mut client, _rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("submit-ws-hedge-reduce-test-001");
    let order_any = add_reduce_only_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    let message = wait_for_ws_trading_method(&captured_ws_trading_messages, "order.place").await;
    let params = message
        .get("params")
        .and_then(|value| value.as_object())
        .unwrap();
    assert_eq!(
        params.get("positionSide").and_then(|value| value.as_str()),
        expected_position_side
    );
    assert_eq!(
        params.get("reduceOnly").and_then(|value| value.as_bool()),
        expected_reduce_only
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_with_rpi_uses_rpi_time_in_force_over_ws() {
    let (addr, captured_ws_trading_messages) =
        start_exec_test_server_with_ws_trading_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");

    let (mut client, _rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("rpi-ws-test-001"));
    client
        .submit_order(submit_order_command_with_params(&order, Some(rpi_params())))
        .unwrap();

    let message = wait_for_ws_trading_method(&captured_ws_trading_messages, "order.place").await;
    let params = message.get("params").unwrap();
    assert_eq!(
        params.get("timeInForce").and_then(|value| value.as_str()),
        Some("RPI"),
    );
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_ws_rejection_emits_cancel_rejected() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");

    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("cancel-ws-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let submit_cmd = SubmitOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        order_any.init_event().clone(),
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(submit_cmd).unwrap();

    let cancel_cmd = CancelOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("12345")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.cancel_order(cancel_cmd).unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("code=-2011"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_ws_local_venue_order_id_parse_failure_does_not_emit_cancel_rejected() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");

    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("cancel-ws-local-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let cancel_cmd = CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("not-a-number")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(cancel_cmd).unwrap();

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_ws_rejection_emits_modify_rejected() {
    let (addr, _) = start_exec_test_server_with_ws_trading_capture_and_hedge_mode(
        false,
        CommandResponses {
            modify: CommandResponse::VenueReject {
                code: -4028,
                msg: "Price or quantity not changed",
            },
            ..Default::default()
        },
    )
    .await;

    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let base_url_ws_trading = format!("ws://{addr}/ws-fapi/v1");

    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        base_url_http,
        base_url_ws,
        base_url_ws_trading,
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("modify-ws-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let submit_cmd = SubmitOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        order_any.init_event().clone(),
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(submit_cmd).unwrap();

    let modify_cmd = ModifyOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.002")),
        Some(Price::from("51000.00")),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(modify_cmd).unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("code=-4028"));
        }
        other => panic!("Expected ModifyRejected event, was {other:?}"),
    }
}

#[rstest]
#[case::disconnect("disconnect")]
#[case::reset("reset")]
#[case::dispose("dispose")]
#[tokio::test]
async fn test_connect_disconnect_reconnect(#[case] shutdown: &str) {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) =
        registry.scope(|| create_test_execution_client(base_url_http, base_url_ws));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = ustr::Ustr::from("binance-futures-user-streams");
    let handle = registry.handle(*BINANCE_CLIENT_ID, endpoint).unwrap();

    assert!(client.is_connected());
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    match shutdown {
        "reset" => client.reset().unwrap(),
        "dispose" => client.dispose().unwrap(),
        "disconnect" => client.disconnect().await.unwrap(),
        _ => unreachable!(),
    }
    assert!(!client.is_connected());

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_none());

    // Reconnect
    client.connect().await.unwrap();
    assert!(client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_submit_order_with_price_match_sends_price_match_and_omits_price() {
    let (addr, captured_query) = start_exec_test_server_with_order_capture().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let client_order_id = ClientOrderId::new("price-match-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,  // expire_time
        false, // post_only (must be false for price_match)
        false, // reduce_only
        false, // quote_quantity
        None,  // display_qty
        None,  // emulation_trigger
        None,  // trigger_instrument_id
        None,  // contingency_type
        None,  // order_list_id
        None,  // linked_order_ids
        None,  // parent_order_id
        None,  // exec_algorithm_id
        None,  // exec_algorithm_params
        None,  // exec_spawn_id
        None,  // tags
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let params = Params::new(
        [(
            "price_match".to_string(),
            serde_json::Value::String("OPPONENT_5".to_string()),
        )]
        .into(),
    );

    let submit_cmd = SubmitOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        order_any.init_event().clone(),
        None, // exec_algorithm_id
        None, // position_id
        Some(params),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(submit_cmd).unwrap();

    wait_until_async(
        || {
            let captured_query = captured_query.clone();
            async move { captured_query.lock().is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let query = captured_query.lock().clone().unwrap();
    assert_eq!(
        query.get("priceMatch"),
        Some(&"OPPONENT_5".to_string()),
        "priceMatch should be OPPONENT_5"
    );
    assert!(
        !query.contains_key("price"),
        "price must be omitted when priceMatch is set"
    );
    assert_eq!(query.get("type"), Some(&"LIMIT".to_string()));
    assert_eq!(query.get("side"), Some(&"BUY".to_string()));
    assert_eq!(query.get("quantity"), Some(&"0.001".to_string()));

    // Drain the submitted event to confirm the order was processed
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

fn create_test_execution_client_with_ws_trading(
    base_url_http: String,
    base_url_ws: String,
    base_url_ws_trading: String,
) -> (
    BinanceFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BINANCE-001");
    let client_id = *BINANCE_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BINANCE_VENUE,
        OmsType::Hedging,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = BinanceExecutionClientConfig {
        account_id,
        product_type: BinanceProductType::UsdM,
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        base_url_ws_trading: Some(base_url_ws_trading),
        use_ws_trading: true,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        ..Default::default()
    };

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = BinanceFuturesExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

async fn recv_until<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) -> ExecutionEvent
where
    F: Fn(&ExecutionEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("Execution event channel closed");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("Timed out waiting for matching execution event")
}

type WsInjector = Arc<tokio::sync::broadcast::Sender<String>>;

#[rstest]
#[case::usdm(
    BinanceProductType::UsdM,
    "BTCUSDT",
    "BTCUSDT-PERP.BINANCE",
    "BTCUSD_260925.BINANCE",
    Currency::USDT()
)]
#[case::coinm(
    BinanceProductType::CoinM,
    "BTCUSD_260925",
    "BTCUSD_260925.BINANCE",
    "BTCUSDT-PERP.BINANCE",
    Currency::USD()
)]
#[tokio::test]
async fn test_connect_restores_active_order_ownership(
    #[case] product_type: BinanceProductType,
    #[case] symbol: &str,
    #[case] instrument: &str,
    #[case] other_product: &str,
    #[case] quote_currency: Currency,
    #[values(OrderType::Limit, OrderType::StopLimit)] order_type: OrderType,
    #[values(false, true)] partially_filled: bool,
) {
    let (addr, injector) = start_injectable_test_server().await;
    let (mut client, mut rx, cache) = create_test_execution_client_for_product(
        format!("http://{addr}"),
        format!("ws://{addr}/ws-inject"),
        product_type,
    );
    let account_id = AccountId::from("BINANCE-001");
    let cid = ClientOrderId::from("retained-owner");
    let instrument_id = InstrumentId::from(instrument);
    add_test_account_to_cache(&cache, account_id);

    for (index, (id, order_instrument, owner_account, strategy, reconciled)) in [
        (cid, instrument_id, account_id, test_strategy_id(), false),
        (
            ClientOrderId::from("retained-other-product"),
            InstrumentId::from(other_product),
            account_id,
            test_strategy_id(),
            false,
        ),
        (
            ClientOrderId::from("retained-other-account"),
            instrument_id,
            AccountId::from("BINANCE-002"),
            test_strategy_id(),
            false,
        ),
        (
            ClientOrderId::from("retained-external"),
            instrument_id,
            account_id,
            StrategyId::external(),
            false,
        ),
        (
            ClientOrderId::from("retained-claimed"),
            instrument_id,
            account_id,
            test_strategy_id(),
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let order = OrderTestBuilder::new(order_type)
            .client_order_id(id)
            .strategy_id(strategy)
            .instrument_id(order_instrument)
            .quantity(Quantity::from("3"))
            .price(Price::from("50000.00"))
            .trigger_price(Price::from("49000.00"))
            .build();

        let OrderEventAny::Accepted(mut accepted) = TestOrderEventStubs::accepted(
            &order,
            owner_account,
            VenueOrderId::from((8_886_774 + index).to_string()),
        ) else {
            panic!("Expected acceptance stub")
        };

        accepted.reconciliation = reconciled;
        let accepted = OrderEventAny::Accepted(accepted);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();

        if id == cid && partially_filled {
            let fill = OrderFilledSpec::builder()
                .strategy_id(test_strategy_id())
                .instrument_id(instrument_id)
                .client_order_id(id)
                .account_id(account_id)
                .venue_order_id(VenueOrderId::from("8886774"))
                .order_type(order_type)
                .trade_id(TradeId::from("4242"))
                .last_qty(Quantity::from("1"))
                .last_px(Price::from("50000.00"))
                .build();
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(fill))
                .unwrap();
        }
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    let mut update: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    update["o"]["s"] = json!(symbol);
    update["o"]["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_FUTURES_BROKER_ID));
    update["o"]["o"] = json!("LIMIT");
    update["o"]["ot"] = json!("LIMIT");
    update["o"]["sp"] = json!("0");
    update["o"]["q"] = json!("3");
    update["o"]["p"] = json!("50000");
    if partially_filled {
        let mut replay = update.clone();
        replay["o"]["x"] = json!("TRADE");
        replay["o"]["X"] = json!("PARTIALLY_FILLED");
        replay["o"]["l"] = json!("1");
        replay["o"]["z"] = json!("1");
        replay["o"]["L"] = json!("50000");
        replay["o"]["t"] = json!(4242);
        injector.send(replay.to_string()).unwrap();
    }

    injector.send(update.to_string()).unwrap();
    update["o"]["x"] = json!("AMENDMENT");
    update["o"]["q"] = json!("4");
    update["o"]["p"] = json!("51000");
    injector.send(update.to_string()).unwrap();
    update["o"]["x"] = json!("TRADE");
    update["o"]["X"] = json!("PARTIALLY_FILLED");
    update["o"]["l"] = json!("1");
    update["o"]["z"] = json!("1");
    update["o"]["L"] = json!("51000");
    update["o"]["t"] = json!(98_765_432);
    injector.send(update.to_string()).unwrap();
    update["o"]["x"] = json!("CANCELED");
    update["o"]["X"] = json!("CANCELED");
    injector.send(update.to_string()).unwrap();
    for external in [
        "external-order",
        "retained-other-product",
        "retained-other-account",
        "retained-external",
        "retained-claimed",
    ] {
        update["o"]["c"] = json!(external);
        injector.send(update.to_string()).unwrap();
    }

    for expected in ["updated", "filled", "canceled"] {
        let event = recv_until(&mut rx, |event| {
            !matches!(event, ExecutionEvent::Account(_))
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            panic!("Expected typed {expected}, received {event:?}")
        };

        assert_eq!(event.strategy_id(), test_strategy_id());
        assert_eq!(event.client_order_id(), cid);
        assert_eq!(event.instrument_id(), instrument_id);
        assert_eq!(event.account_id(), Some(account_id));
        assert_eq!(event.venue_order_id(), Some(VenueOrderId::from("8886774")));

        match (expected, event) {
            ("updated", OrderEventAny::Updated(event)) => {
                let expected = OrderUpdated::new(
                    test_trader_id(),
                    test_strategy_id(),
                    instrument_id,
                    cid,
                    Quantity::from("4"),
                    event.event_id,
                    UnixNanos::from_millis(1_568_879_465_651),
                    event.ts_init,
                    false,
                    Some(VenueOrderId::from("8886774")),
                    Some(account_id),
                    Some(Price::from("51000.00")),
                    None,
                    None,
                    false,
                    None,
                );
                assert_eq!(event, expected);
            }
            ("filled", OrderEventAny::Filled(event)) => {
                let expected = OrderFilled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    instrument_id,
                    cid,
                    VenueOrderId::from("8886774"),
                    account_id,
                    TradeId::from("98765432"),
                    OrderSide::Buy,
                    order_type,
                    Quantity::from("1"),
                    Price::from("51000.00"),
                    quote_currency,
                    LiquiditySide::Taker,
                    event.event_id,
                    UnixNanos::from_millis(1_568_879_465_651),
                    event.ts_init,
                    false,
                    Some(PositionId::from(format!("{instrument}-LONG"))),
                    Some(Money::from("0 USDT")),
                    None,
                    None,
                );

                assert_eq!(event, expected);
            }
            ("canceled", OrderEventAny::Canceled(event)) => {
                let expected = OrderCanceled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    instrument_id,
                    cid,
                    event.event_id,
                    UnixNanos::from_millis(1_568_879_465_651),
                    event.ts_init,
                    false,
                    Some(VenueOrderId::from("8886774")),
                    Some(account_id),
                    None,
                    None,
                );
                assert_eq!(event, expected);
            }
            (_, event) => panic!("Expected {expected}, received {event:?}"),
        }
    }

    for external in [
        "external-order",
        "retained-other-product",
        "retained-other-account",
        "retained-external",
        "retained-claimed",
    ] {
        let event = recv_until(&mut rx, |event| {
            !matches!(event, ExecutionEvent::Account(_))
        })
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("Expected external report, received {event:?}")
        };

        assert_eq!(report.client_order_id, Some(ClientOrderId::from(external)));
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument_id);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_tracked_trade_fill_at_amended_quantity_stays_open() {
    let (addr, injector) = start_injectable_test_server().await;
    let (mut client, mut rx, cache) =
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws-inject"));
    let account = AccountId::from("BINANCE-001");
    let id = ClientOrderId::from("TEST");
    let venue_id = VenueOrderId::from("8886774");
    add_test_account_to_cache(&cache, account);
    add_test_instrument_to_cache(&cache);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.004"))
        .price(Price::from("7100.50"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account, venue_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    let (mut manager, engine) =
        execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));
    wait_until_async(
        || async { injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;
    let mut trade: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_trade.json"
    ))
    .unwrap();
    trade["o"]["ps"] = json!("BOTH");
    trade["o"]["q"] = json!("0.004");
    let mut amendment = trade.clone();
    amendment["o"]["x"] = json!("AMENDMENT");
    amendment["o"]["X"] = json!("NEW");
    amendment["o"]["q"] = json!("0.003");
    amendment["o"]["p"] = json!("7200.00");

    for field in ["l", "z", "L", "ap", "n"] {
        amendment["o"][field] = json!("0");
    }

    amendment["o"]["t"] = json!(0);
    injector.send(amendment.to_string()).unwrap();

    for (status, last, total, trade_id, expected) in [
        (
            "PARTIALLY_FILLED",
            "0.003",
            "0.003",
            12_345_678,
            OrderStatus::PartiallyFilled,
        ),
        ("FILLED", "0.001", "0.004", 12_345_679, OrderStatus::Filled),
    ] {
        trade["o"]["X"] = json!(status);
        trade["o"]["l"] = json!(last);
        trade["o"]["z"] = json!(total);
        trade["o"]["t"] = json!(trade_id);
        injector.send(trade.to_string()).unwrap();

        loop {
            let ExecutionEvent::Order(event) = recv_until(&mut rx, is_order_or_report).await else {
                panic!("Expected a tracked order event");
            };

            manager.process_order_event(&event, &engine);

            if matches!(event, OrderEventAny::Filled(_)) {
                break;
            }
        }

        let order = cache.borrow().order_owned(&id).unwrap();
        assert_eq!(order.status(), expected);
        assert_eq!(order.quantity(), Quantity::from("0.004"));
        assert_eq!(order.price(), Some(Price::from("7200.00")));
        assert_eq!(order.filled_qty(), Quantity::from(total));
    }

    let order = cache.borrow().order_owned(&id).unwrap();
    assert_eq!(
        order.trade_ids(),
        vec![&TradeId::from("12345678"), &TradeId::from("12345679")]
    );
}

#[rstest]
#[case::coinm_default(BinanceProductType::CoinM, None, Some(Money::from("0.00012 BTC")))]
#[case::coinm_full(
    BinanceProductType::CoinM,
    Some(false),
    Some(Money::from("0.00012 BTC"))
)]
#[case::usdm_default(BinanceProductType::UsdM, None, Some(Money::from("0.01 USDT")))]
#[case::usdm_full(BinanceProductType::UsdM, Some(false), Some(Money::from("0.01 USDT")))]
#[case::usdm_lite(BinanceProductType::UsdM, Some(true), None)]
#[tokio::test]
async fn test_tracked_trade_fill(
    #[case] product_type: BinanceProductType,
    #[case] use_trade_lite: Option<bool>,
    #[case] commission: Option<Money>,
    #[values(false, true)] use_factory: bool,
) {
    let (symbol, instrument_id, quantity, currency) = match product_type {
        BinanceProductType::CoinM => (
            "BTCUSD_260925",
            InstrumentId::from("BTCUSD_260925.BINANCE"),
            Quantity::from("1"),
            Currency::USD(),
        ),
        BinanceProductType::UsdM => (
            "BTCUSDT",
            test_instrument_id(),
            Quantity::from("0.001"),
            Currency::USDT(),
        ),
        _ => unreachable!(),
    };

    let (addr, injector) = start_injectable_test_server().await;

    let mut config = BinanceExecutionClientConfig {
        product_type,
        environment: BinanceEnvironment::Testnet,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws-inject")),
        use_ws_trading: false,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        ..Default::default()
    };

    if let Some(enabled) = use_trade_lite {
        config.use_trade_lite = enabled;
    }

    let cache = Rc::new(RefCell::new(Cache::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);
    let mut client =
        create_test_execution_client_from_config(&config, cache.clone(), use_factory).unwrap();
    add_test_account_to_cache(&cache, config.account_id);
    let cid = ClientOrderId::from("TEST");
    let venue_order_id = VenueOrderId::from("8886774");
    let price = Price::from("7100.50");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(price)
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, config.account_id, venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { injector.receiver_count() == 1 },
        Duration::from_secs(5),
    )
    .await;

    let mut full: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_trade.json"
    ))
    .unwrap();
    full["o"]["X"] = json!("FILLED");
    full["o"]["ps"] = json!("BOTH");

    if product_type == BinanceProductType::CoinM {
        full["o"]["s"] = json!(symbol);

        for field in ["q", "l", "z"] {
            full["o"][field] = json!("1");
        }

        full["o"]["N"] = json!("BTC");
        full["o"]["n"] = json!("0.00012000");
    } else {
        let lite = include_str!("../../../test_data/futures/user_data_json/trade_lite.json");
        injector.send(lite.to_string()).unwrap();
    }

    if !config.use_trade_lite {
        injector.send(full.to_string()).unwrap();
    }

    let non_account = |event: &ExecutionEvent| !matches!(event, ExecutionEvent::Account(_));
    let event = recv_until(&mut rx, non_account).await;

    let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = event else {
        panic!("Expected a tracked fill, received {event:?}");
    };

    let expected = OrderFilled::new(
        test_trader_id(),
        test_strategy_id(),
        instrument_id,
        cid,
        venue_order_id,
        config.account_id,
        TradeId::from("12345678"),
        OrderSide::Buy,
        OrderType::Limit,
        quantity,
        price,
        currency,
        LiquiditySide::Maker,
        fill.event_id,
        UnixNanos::from_millis(1_568_879_465_651),
        fill.ts_init,
        false,
        None,
        commission,
        None,
        None,
    );

    assert_eq!(fill, expected);

    if config.use_trade_lite {
        injector.send(full.to_string()).unwrap();
    }

    // The next order on the same stream bounds the check for duplicate fills and reports
    let mut marker: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/futures/user_data_json/order_update_new.json"
    ))
    .unwrap();
    marker["o"]["s"] = json!(symbol);
    marker["o"]["c"] = json!("other-order");
    marker["o"]["i"] = json!(8_886_775);
    marker["o"]["q"] = json!(quantity.to_string());
    injector.send(marker.to_string()).unwrap();
    let next = recv_until(&mut rx, non_account).await;
    client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = next else {
        panic!("Expected the next order, received {next:?}");
    };

    let order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("other-order"))
    );
    assert_eq!(report.venue_order_id, VenueOrderId::from("8886775"));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), quantity);
}

async fn handle_ws_injectable_connection(mut socket: WebSocket, injector: WsInjector) {
    let mut rx = injector.subscribe();

    loop {
        tokio::select! {
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
                            && parsed.get("method").and_then(|m| m.as_str()) == Some("SUBSCRIBE")
                        {
                            let id = parsed.get("id").and_then(|v| v.as_u64()).unwrap_or(1);
                            let resp = json!({"result": null, "id": id});
                            let _result = socket.send(Message::Text(resp.to_string().into())).await;
                        }
                    }
                    None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            Ok(injected) = rx.recv() => {
                let _result = socket.send(Message::Text(injected.into())).await;
            }
        }
    }
}

fn with_ws_injector(router: Router) -> (Router, WsInjector) {
    let (tx, _) = tokio::sync::broadcast::channel::<String>(16);
    let ws_injector: WsInjector = Arc::new(tx);

    let inj = ws_injector.clone();
    let injectable_ws = axum::routing::get(move |ws: axum::extract::WebSocketUpgrade| {
        let inj = inj.clone();
        async move { ws.on_upgrade(move |socket| handle_ws_injectable_connection(socket, inj)) }
    });

    let router = router
        .route("/ws-inject", injectable_ws.clone())
        .route("/ws-inject/{listen_key}", injectable_ws);

    (router, ws_injector)
}

async fn start_injectable_test_server() -> (SocketAddr, WsInjector) {
    let (router, ws_injector) = with_ws_injector(create_exec_test_router());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    (addr, ws_injector)
}

#[rstest]
#[tokio::test]
async fn test_order_trade_update_rejects_missing_precision_metadata() {
    let (addr, ws_injector) = start_injectable_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws-inject");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { ws_injector.receiver_count() > 0 },
        Duration::from_secs(5),
    )
    .await;

    let mut order_update = json!({
        "e": "ORDER_TRADE_UPDATE",
        "T": 1_568_879_465_651_i64,
        "E": 1_568_879_465_651_i64,
        "o": {
            "s": "UNLISTEDUSDT",
            "c": "test-cache-miss",
            "S": "BUY",
            "o": "LIMIT",
            "f": "GTC",
            "q": "0.001",
            "p": "50000.00",
            "ap": "50000.00",
            "sp": "0",
            "x": "TRADE",
            "X": "PARTIALLY_FILLED",
            "i": 9_999_999,
            "l": "0.001",
            "z": "0.001",
            "L": "50000.00",
            "N": "USDT",
            "n": "0.01000000",
            "T": 1_568_879_465_651_i64,
            "t": 12_345_678,
            "b": "0",
            "a": "0",
            "m": true,
            "R": false,
            "wt": "CONTRACT_PRICE",
            "ot": "LIMIT",
            "ps": "LONG",
            "cp": false,
            "AP": "0",
            "cr": "0",
            "pP": false,
            "si": 0,
            "ss": 0,
            "rp": "0",
            "V": "EXPIRE_TAKER"
        }
    });
    ws_injector.send(order_update.to_string()).unwrap();

    order_update["o"]["s"] = json!("BTCUSDT");
    order_update["o"]["c"] = json!("test-known-symbol");
    order_update["o"]["i"] = json!(9_999_998);
    order_update["o"]["t"] = json!(12_345_679);
    ws_injector.send(order_update.to_string()).unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(_) | ExecutionEvent::Order(_))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _)) = event else {
        panic!("Expected report for BTCUSDT, received {event:?}");
    };

    assert_eq!(
        report.instrument_id,
        InstrumentId::from("BTCUSDT-PERP.BINANCE")
    );
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("test-known-symbol"))
    );
}

#[rstest]
#[tokio::test]
async fn test_query_account_does_not_block_within_runtime() {
    let addr = start_exec_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url_http, base_url_ws);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*BINANCE_CLIENT_ID),
        AccountId::from("BINANCE-001"),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    let result = client.query_account(cmd);
    result.unwrap();

    match recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Account(_))).await {
        ExecutionEvent::Account(_) => {}
        other => panic!("Expected Account event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_tagged_ws_mutations_use_known_venue_identity(#[values(false, true)] modify: bool) {
    let (addr, captured) = start_exec_test_server_with_ws_trading_capture().await;
    let (mut client, _rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        format!("ws://{addr}/ws-fapi/v1"),
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::new("O-20260922-160119-V2-000-8");
    add_limit_order_to_cache(&cache, client_order_id);

    let method = if modify {
        client
            .modify_order(modify_order_command(client_order_id))
            .unwrap();
        "order.modify"
    } else {
        client
            .cancel_order(cancel_order_command(client_order_id))
            .unwrap();
        "order.cancel"
    };

    let message = wait_for_ws_trading_method(&captured, method).await;
    let shutdown_error = client.disconnect().await.err().map(|e| e.to_string());
    let params = message.get("params").unwrap();
    assert_eq!(
        params.get("symbol").and_then(serde_json::Value::as_str),
        Some("BTCUSDT")
    );
    assert_eq!(
        params.get("orderId").and_then(serde_json::Value::as_i64),
        Some(12345)
    );
    assert_eq!(params.get("origClientOrderId"), None);
    assert_eq!(
        shutdown_error,
        (!modify).then(|| format!(
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"{client_order_id}\"]; venue orders may remain open"
        ))
    );
}

#[rstest]
#[case::cancel(false, false, false)]
#[case::modify(true, false, false)]
#[case::algo(false, true, false)]
#[case::batch(false, false, true)]
#[tokio::test]
async fn test_tagged_lookup_failure_denies_before_submission(
    #[case] modify: bool,
    #[case] algo: bool,
    #[case] batch: bool,
    #[values(false, true)] websocket: bool,
    #[values(-2013, -2015, 0)] code: i64,
) {
    let mutations = Arc::new(AtomicUsize::new(0));
    let requests = mutations.clone();
    let captured = Arc::new(parking_lot::Mutex::new(Vec::new()));

    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses: CommandResponses::default(),
        request_count: Arc::new(AtomicUsize::new(0)),
        captured_queries: None,
        captured_ws_trading_messages: Some(captured.clone()),
        report_fixture_mode: ReportFixtureMode::Empty,
        hedge_mode: false,
    })
    .layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let requests = requests.clone();
            async move {
                if matches!(
                    request.uri().path(),
                    "/fapi/v1/order" | "/fapi/v1/algoOrder"
                ) && request.method() == axum::http::Method::GET
                {
                    if code == 0 {
                        return axum::Json(json!({"invalid": "order response"})).into_response();
                    }

                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({"code": code, "msg": "lookup failed"})),
                    )
                        .into_response();
                }

                if matches!(
                    request.uri().path(),
                    "/fapi/v1/order" | "/fapi/v1/algoOrder" | "/fapi/v1/batchOrders"
                ) {
                    requests.fetch_add(1, Ordering::Relaxed);
                }

                next.run(request).await
            }
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (mut client, mut rx, cache) = if websocket {
        create_test_execution_client_with_ws_trading(
            format!("http://{addr}"),
            format!("ws://{addr}/ws"),
            format!("ws://{addr}/ws-fapi/v1"),
        )
    } else {
        create_test_execution_client(format!("http://{addr}"), format!("ws://{addr}/ws"))
    };

    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::new("O-20260922-160119-V2-000-8");

    if algo {
        add_stop_market_order_to_cache(&cache, client_order_id, OrderSide::Buy, false);
    } else {
        add_limit_order_to_cache(&cache, client_order_id);
    }

    let command_id = nautilus_core::UUID4::new();

    if modify {
        let mut command = modify_order_command(client_order_id);
        command.command_id = command_id;
        command.venue_order_id = None;
        client.modify_order(command).unwrap();
    } else if batch {
        let mut command = cancel_order_command_without_venue_id(client_order_id);
        command.command_id = command_id;
        client
            .batch_cancel_orders(batch_cancel_order_command_from_cancels(vec![command]))
            .unwrap();
    } else {
        let mut command = cancel_order_command_without_venue_id(client_order_id);
        command.command_id = command_id;
        client.cancel_order(command).unwrap();
    }

    let event = recv_until(&mut rx, |event| match event {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
            modify && event.client_order_id == client_order_id
        }
        ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
            modify && event.client_order_id == client_order_id
        }
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => {
            !modify && event.client_order_id == client_order_id
        }
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            !modify && event.client_order_id == client_order_id
        }
        _ => false,
    })
    .await;

    let shutdown_error = client.disconnect().await.err().map(|e| e.to_string());
    server.abort();

    let (actual_id, reason, venue_id, cause) = match event {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) if modify => (
            event.client_order_id,
            event.reason,
            event.venue_order_id,
            event.causation_id,
        ),
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) if !modify => (
            event.client_order_id,
            event.reason,
            event.venue_order_id,
            event.causation_id,
        ),
        _ => panic!("Expected matching command refusal, was {event:?}"),
    };

    assert_eq!(cause, Some(command_id));
    assert_eq!(actual_id, client_order_id);
    assert_eq!(venue_id, None);

    if code != -2013 {
        assert!(reason.contains("before submission"));
    }

    if code != 0 {
        assert!(reason.contains(&code.to_string()));
    }

    assert_eq!(mutations.load(Ordering::Relaxed), 0);
    assert!(!captured.lock().iter().any(|message| matches!(
        message["method"].as_str(),
        Some("order.cancel" | "order.modify")
    )));
    assert_eq!(
        shutdown_error,
        (!modify).then(|| format!(
            "Binance Futures shutdown failed: Unresolved cancellations at shutdown: client order IDs [\"{client_order_id}\"]; venue orders may remain open"
        ))
    );
}
