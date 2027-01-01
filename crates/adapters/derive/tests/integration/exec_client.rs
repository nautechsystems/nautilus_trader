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

//! Integration tests for `DeriveExecutionClient` against local REST and WS mocks.
//!
//! Covers the lifecycle (connect, private channel subscription, disconnect),
//! the order operations (submit / cancel / modify / batch-cancel / query),
//! report generation (open / history / fill / position), and the private
//! WS dispatch loop. Uses minimal axum mocks that record the incoming
//! request bodies and let tests inject responses or push WS frames.

use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use nautilus_common::{
    cache::{Cache, ORDER_NOT_FOUND},
    clients::{ExecutionClient, ExecutionReportTask},
    clock::VirtualClock,
    live::runner::{
        replace_data_event_sender, replace_exec_event_sender, replace_system_event_sender,
    },
    messages::{
        DataEvent, ExecutionEvent, SystemEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, ExecutionReport, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
        },
        system::SocketState,
    },
    runner::{TimeEventMessage, TimeEventSender, set_time_event_sender},
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_derive::{
    common::{
        consts::{DERIVE_VENUE, MIN_SIGNATURE_TTL, TRIGGER_ORDER_SIGNATURE_TTL},
        credential::DeriveCredential,
        enums::DeriveEnvironment,
        parse::parse_derive_instrument_any,
        urls,
    },
    config::DeriveExecutionClientConfig,
    execution::DeriveExecutionClient,
    http::{
        DeriveCredentials, DeriveHttpClient, DeriveHttpError,
        models::{DeriveInstrument, DerivePosition, DeriveSubaccount},
        parse::parse_derive_subaccount_to_balances,
        query::{DeriveGetSubaccountParams, DeriveGetTriggerOrdersParams},
    },
    websocket::dispatch::ORDER_DEDUP_CAPACITY,
};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    manager::{ExecutionManager, ExecutionManagerConfig},
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::{Data, QuoteTick},
    enums::{
        AccountType, AvgPxReconciliation, ContingencyType, LiquiditySide, OmsType, OrderSide,
        OrderStatus, OrderType, PositionSide, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderEventAny, OrderEventType,
        OrderInitialized, OrderPendingCancel, OrderPendingUpdate, OrderSubmitted, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    instruments::Instrument,
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    reports::{ExecutionMassStatus, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use ustr::Ustr;

const TEST_WALLET: &str = "0x000000000000000000000000000000000000aaaa";
const TEST_SESSION_KEY: &str = "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd";
const TEST_SUBACCOUNT: u64 = 30769;
const TEST_DOMAIN_SEPARATOR: &str =
    "0x2222222222222222222222222222222222222222222222222222222222222222";
const TEST_ACTION_TYPEHASH: &str =
    "0x1111111111111111111111111111111111111111111111111111111111111111";
const TEST_TRADE_MODULE_ADDRESS: &str = "0x000000000000000000000000000000000000bbbb";

#[derive(Clone, Default)]
struct RestState {
    order_writes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    get_account_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    cancel_on_disconnect: Arc<AtomicBool>,
    get_account_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    get_account_reply_at: Arc<tokio::sync::Mutex<Option<tokio::time::Instant>>>,
    get_account_lag_reads: Arc<AtomicUsize>,
    get_subaccount_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    get_order_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    open_orders_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    trigger_orders_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    order_history_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    trade_history_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    positions_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    ticker_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    get_instrument_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subaccount_response: Arc<tokio::sync::Mutex<Value>>,
    open_orders_response: Arc<tokio::sync::Mutex<Value>>,
    trigger_orders_response: Arc<tokio::sync::Mutex<Value>>,
    order_history_response: Arc<tokio::sync::Mutex<Value>>,
    order_history_pages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    trade_history_response: Arc<tokio::sync::Mutex<Value>>,
    trade_history_pages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    positions_response: Arc<tokio::sync::Mutex<Value>>,
    get_order_response: Arc<tokio::sync::Mutex<Value>>,
    get_order_responses: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
    get_instrument_response: Arc<tokio::sync::Mutex<Value>>,
}

#[derive(Clone)]
struct WsState {
    cancel_on_disconnect: Arc<AtomicBool>,
    cancel_on_disconnect_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    cancel_on_disconnect_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    login_cancel_on_disconnect: Arc<tokio::sync::Mutex<Vec<bool>>>,
    connection_count: Arc<AtomicUsize>,
    request_methods: Arc<tokio::sync::Mutex<Vec<Vec<String>>>>,
    login_frames: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subscribe_frames: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subscribe_status: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    reject_first_login: Arc<AtomicBool>,
    reject_next_recovery_login: Arc<AtomicBool>,
    drop_next_recovery_login_reply: Arc<AtomicBool>,
    login_failures_after_first: Arc<AtomicUsize>,
    disconnect_after_subscribe: Arc<AtomicBool>,
    // Order entry now flows over the WebSocket Trading API. Each vector holds
    // the `params` object of a captured `private/*` frame so assertions read
    // the signed body fields directly (`body["instrument_name"]`, etc.).
    submitted_orders: Arc<tokio::sync::Mutex<Vec<Value>>>,
    submitted_order_received_at_secs: Arc<tokio::sync::Mutex<Vec<u64>>>,
    submitted_trigger_orders: Arc<tokio::sync::Mutex<Vec<Value>>>,
    cancelled_orders: Arc<tokio::sync::Mutex<Vec<Value>>>,
    cancelled_trigger_orders: Arc<tokio::sync::Mutex<Vec<Value>>>,
    cancelled_labels: Arc<tokio::sync::Mutex<Vec<Value>>>,
    label_open_orders: Arc<tokio::sync::Mutex<Option<Vec<Value>>>>,
    cancel_by_instrument_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    cancel_all_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    replace_orders: Arc<tokio::sync::Mutex<Vec<Value>>>,
    // Injected JSON-RPC reply body (without `id`) per private method. When set,
    // the mock merges the request `id` and returns it instead of the default
    // success result, e.g. `json!({"error": {"code": -32602, "message": "x"}})`.
    order_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    trigger_order_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    cancel_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    cancel_trigger_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    cancel_by_instrument_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    cancel_by_label_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    replace_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    replace_notification_before_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    order_notification_before_reply: Arc<tokio::sync::Mutex<Option<Value>>>,
    write_reply_delay: Arc<tokio::sync::Mutex<Duration>>,
    notification_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    notification_rx: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Value>>>>,
    native_orders: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
}

impl Default for WsState {
    fn default() -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

        Self {
            cancel_on_disconnect: Arc::new(AtomicBool::new(false)),
            cancel_on_disconnect_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancel_on_disconnect_reply: Arc::new(tokio::sync::Mutex::new(None)),
            login_cancel_on_disconnect: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            connection_count: Arc::new(AtomicUsize::new(0)),
            request_methods: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            login_frames: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscribe_frames: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscribe_status: Arc::new(tokio::sync::Mutex::new(None)),
            reject_first_login: Arc::new(AtomicBool::new(false)),
            reject_next_recovery_login: Arc::new(AtomicBool::new(false)),
            drop_next_recovery_login_reply: Arc::new(AtomicBool::new(false)),
            login_failures_after_first: Arc::new(AtomicUsize::new(0)),
            disconnect_after_subscribe: Arc::new(AtomicBool::new(false)),
            submitted_orders: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            submitted_order_received_at_secs: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            submitted_trigger_orders: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancelled_orders: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancelled_trigger_orders: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancelled_labels: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            label_open_orders: Arc::new(tokio::sync::Mutex::new(None)),
            cancel_by_instrument_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancel_all_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            replace_orders: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            order_reply: Arc::new(tokio::sync::Mutex::new(None)),
            trigger_order_reply: Arc::new(tokio::sync::Mutex::new(None)),
            cancel_reply: Arc::new(tokio::sync::Mutex::new(None)),
            cancel_trigger_reply: Arc::new(tokio::sync::Mutex::new(None)),
            cancel_by_instrument_reply: Arc::new(tokio::sync::Mutex::new(None)),
            cancel_by_label_reply: Arc::new(tokio::sync::Mutex::new(None)),
            replace_reply: Arc::new(tokio::sync::Mutex::new(None)),
            replace_notification_before_reply: Arc::new(tokio::sync::Mutex::new(None)),
            order_notification_before_reply: Arc::new(tokio::sync::Mutex::new(None)),
            write_reply_delay: Arc::new(tokio::sync::Mutex::new(Duration::ZERO)),
            native_orders: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            notification_tx: tx,
            notification_rx: Arc::new(tokio::sync::Mutex::new(Some(rx))),
        }
    }
}

impl WsState {
    fn push_notification(&self, frame: Value) {
        self.notification_tx
            .send(frame)
            .expect("notification queue closed");
    }
}

async fn handle_rest_health() -> impl IntoResponse {
    StatusCode::OK
}

async fn wait_for_http_health(addr: SocketAddr) {
    let health_url = format!("http://{addr}/health");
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
}

async fn handle_get_subaccount(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.get_subaccount_calls.lock().await.push(parsed);
    let response = state.subaccount_response.lock().await.clone();
    let body = if response.is_null() {
        json!({"id": 1, "result": sample_subaccount_json()})
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_order(State(state): State<RestState>, body: axum::body::Bytes) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.get_order_calls.lock().await.push(parsed.clone());
    let mut response = state.get_order_response.lock().await.clone();
    if response.is_null() {
        response = state
            .get_order_responses
            .lock()
            .await
            .get(parsed["order_id"].as_str().unwrap_or_default())
            .cloned()
            .unwrap_or(Value::Null);
    }

    let body = if response.is_null() {
        json!({"id": 1, "result": sample_order_json()})
    } else if response.get("error").is_some() {
        response
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_open_orders(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.open_orders_calls.lock().await.push(parsed);
    let response = state.open_orders_response.lock().await.clone();
    let body = if response.is_null() {
        json!({"id": 1, "result": {"orders": [sample_order_json()], "subaccount_id": TEST_SUBACCOUNT}})
    } else if response.get("error").is_some() {
        response
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_trigger_orders(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.trigger_orders_calls.lock().await.push(parsed);
    let response = state.trigger_orders_response.lock().await.clone();
    let body = if response.is_null() {
        json!({"id": 1, "result": {"orders": [], "subaccount_id": TEST_SUBACCOUNT}})
    } else if response.get("error").is_some() {
        response
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_order_history(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.order_history_calls.lock().await.push(parsed);

    let mut pages = state.order_history_pages.lock().await;
    if let Some(page) = pages.try_remove(0) {
        return (StatusCode::OK, Json(json!({"id": 1, "result": page}))).into_response();
    }

    drop(pages);

    let response = state.order_history_response.lock().await.clone();
    let body = if response.is_null() {
        // Default: empty page so by-label fallbacks terminate.
        json!({
            "id": 1,
            "result": {
                "orders": [],
                "pagination": {"count": 0, "num_pages": 0},
                "subaccount_id": TEST_SUBACCOUNT,
            }
        })
    } else if response.get("error").is_some() {
        response
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_trade_history(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.trade_history_calls.lock().await.push(parsed);

    // `trade_history_pages` lets pagination tests sequence one response per
    // call; when empty, fall back to the single canned response.
    let mut pages = state.trade_history_pages.lock().await;
    if let Some(page) = pages.try_remove(0) {
        return (StatusCode::OK, Json(json!({"id": 1, "result": page}))).into_response();
    }

    drop(pages);

    let response = state.trade_history_response.lock().await.clone();
    let body = if response.is_null() {
        json!({
            "id": 1,
            "result": {
                "trades": [],
                "pagination": {"count": 0, "num_pages": 0},
                "subaccount_id": TEST_SUBACCOUNT,
            }
        })
    } else if response.get("error").is_some() {
        response
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_positions(State(state): State<RestState>, body: axum::body::Bytes) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.positions_calls.lock().await.push(parsed);
    let response = state.positions_response.lock().await.clone();
    let body = if response.is_null() {
        json!({
            "id": 1,
            "result": {"positions": [], "subaccount_id": TEST_SUBACCOUNT}
        })
    } else if response.get("error").is_some() {
        response
    } else {
        json!({"id": 1, "result": response})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_ticker(State(state): State<RestState>, body: axum::body::Bytes) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.ticker_calls.lock().await.push(parsed);

    let ticker = sample_ticker_json("ETH-PERP", 1_700_000_000_013_i64);
    (StatusCode::OK, Json(json!({"id": 1, "result": ticker}))).into_response()
}

async fn handle_get_instrument(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.get_instrument_calls.lock().await.push(parsed.clone());
    let response = state.get_instrument_response.lock().await.clone();
    if response.get("error").is_some() {
        return (StatusCode::OK, Json(response)).into_response();
    }

    let mut result = if response.is_null() {
        sample_instrument_json()
    } else {
        response
    };

    // Echo the requested name so a fetch for any instrument returns a
    // definition whose name matches the order that triggered it.
    if let Some(requested) = parsed.get("instrument_name").and_then(Value::as_str) {
        result["instrument_name"] = Value::String(requested.to_string());
    }

    (StatusCode::OK, Json(json!({"id": 1, "result": result}))).into_response()
}

async fn handle_get_account(State(state): State<RestState>, body: axum::body::Bytes) -> Response {
    let params: Value = serde_json::from_slice(&body).unwrap();
    state.get_account_calls.lock().await.push(params);
    let override_reply = state.get_account_reply.lock().await.clone();

    let lagging = state
        .get_account_lag_reads
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok();

    let reply = override_reply.unwrap_or_else(|| {
        let mut reply: Value = serde_json::from_str(include_str!(
            "../../test_data/common/cancel_on_disconnect_account_response.json"
        ))
        .unwrap();
        reply["result"]["cancel_on_disconnect"] =
            json!(!lagging && state.cancel_on_disconnect.load(Ordering::SeqCst));
        reply
    });

    *state.get_account_reply_at.lock().await = Some(tokio::time::Instant::now());
    (StatusCode::OK, Json(reply)).into_response()
}

async fn handle_order_write(State(state): State<RestState>, Json(body): Json<Value>) -> StatusCode {
    state.order_writes.lock().await.push(body);
    StatusCode::BAD_REQUEST
}

async fn start_rest_server(state: RestState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/health", get(handle_rest_health))
        .route("/private/order", post(handle_order_write))
        .route("/private/replace", post(handle_order_write))
        .route("/private/get_account", post(handle_get_account))
        .route("/private/get_subaccount", post(handle_get_subaccount))
        .route("/private/get_order", post(handle_get_order))
        .route("/private/get_open_orders", post(handle_get_open_orders))
        .route(
            "/private/get_trigger_orders",
            post(handle_get_trigger_orders),
        )
        .route("/private/get_order_history", post(handle_get_order_history))
        .route("/private/get_trade_history", post(handle_get_trade_history))
        .route("/private/get_positions", post(handle_get_positions))
        .route("/public/get_ticker", post(handle_get_ticker))
        .route("/public/get_instrument", post(handle_get_instrument))
        .with_state(state);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_http_health(addr).await;
    addr
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<WsState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: WsState) {
    state.connection_count.fetch_add(1, Ordering::SeqCst);

    let connection_index = {
        let mut requests = state.request_methods.lock().await;
        requests.push(Vec::new());
        requests.len() - 1
    };

    let mut notification_rx = None;

    loop {
        tokio::select! {
            biased;
            frame = socket.next() => {
                let Some(Ok(frame)) = frame else { break };
                match frame {
                    Message::Text(text) => {
                        let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
                        let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                        state.request_methods.lock().await[connection_index].push(method.to_string());

                        let params = payload.get("params").cloned().unwrap_or(Value::Null);
                        let request_nonce = params.get("nonce").cloned();
                        let mut reply = match method {
                            "public/login" => {
                                state.login_cancel_on_disconnect.lock().await.push(
                                    state.cancel_on_disconnect.load(Ordering::SeqCst)
                                );
                                let login_count = {
                                    let mut frames = state.login_frames.lock().await;
                                    frames.push(payload.clone());
                                    frames.len()
                                };
                                if login_count > 1
                                    && state.drop_next_recovery_login_reply.swap(false, Ordering::SeqCst)
                                {
                                    continue;
                                }

                                let reject_login = if login_count == 1 {
                                    state.reject_first_login.load(Ordering::SeqCst)
                                } else {
                                    state
                                        .login_failures_after_first
                                        .try_update(
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                            |remaining| remaining.checked_sub(1),
                                        )
                                        .is_ok()
                                };

                                if login_count > 1
                                    && state.reject_next_recovery_login.swap(false, Ordering::SeqCst)
                                {
                                    json!({
                                        "id": id,
                                        "error": {"code": 14026, "message": "session_key_not_found"},
                                    })
                                } else if reject_login {
                                    json!({
                                        "id": id,
                                        "error": {"code": 9002, "message": "Backend unavailable"},
                                    })
                                } else {
                                    json!({"id": id, "result": [TEST_SUBACCOUNT]})
                                }
                            }
                            "subscribe" => {
                                if notification_rx.is_none() {
                                    notification_rx = state.notification_rx.lock().await.take();
                                }
                                state.subscribe_frames.lock().await.push(payload.clone());
                                let channels = payload
                                    .get("params")
                                    .and_then(|p| p.get("channels"))
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();

                                if let Some(status) = state.subscribe_status.lock().await.clone() {
                                    let current_subscriptions = channels
                                        .iter()
                                        .filter(|channel| {
                                            channel
                                                .as_str()
                                                .and_then(|channel| status.get(channel))
                                                .is_some_and(|status| status == "ok")
                                        })
                                        .cloned()
                                        .collect::<Vec<_>>();
                                    json!({
                                        "id": id,
                                        "result": {
                                            "current_subscriptions": current_subscriptions,
                                            "status": status,
                                        },
                                    })
                                } else {
                                    {
                                let status: serde_json::Map<String, Value> = channels.iter()
                                    .filter_map(Value::as_str)
                                    .map(|channel| (channel.to_string(), json!("ok")))
                                    .collect();
                                json!({"id": id, "result": {"current_subscriptions": channels, "status": status}})
                            }
                                }
                            }
                            "private/set_cancel_on_disconnect" => {
                                state.cancel_on_disconnect_calls.lock().await.push(params.clone());
                                let reply = ws_reply(id, &state.cancel_on_disconnect_reply, || {
                                    serde_json::from_str(include_str!(
                                        "../../test_data/common/cancel_on_disconnect_ok_response.json"
                                    )).unwrap()
                                }).await;

                                if reply["result"] == "ok" {
                                    state.cancel_on_disconnect.store(params["enabled"].as_bool().unwrap(), Ordering::SeqCst);
                                }
                                reply
                            }
                            "private/order" if params.get("trigger_type").is_some() => {
                                state
                                    .submitted_trigger_orders
                                    .lock()
                                    .await
                                    .push(params.clone());
                                ws_reply(id, &state.trigger_order_reply, || {
                                    json!({
                                        "result": {
                                            "order": trigger_order_json_with(
                                                "trig-mock-1",
                                                params
                                                    .get("label")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("STRAT-TRIGGER-1"),
                                                params
                                                    .get("direction")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("buy"),
                                                params
                                                    .get("instrument_name")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("ETH-PERP"),
                                                1_700_000_001_000_i64,
                                                params
                                                    .get("order_type")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("market"),
                                                "untriggered",
                                                params
                                                    .get("limit_price")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("3500"),
                                                params
                                                    .get("trigger_price")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("3450"),
                                                params
                                                    .get("trigger_price_type")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("mark"),
                                                params
                                                    .get("trigger_type")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("stoploss"),
                                            ),
                                        }
                                    })
                                })
                                .await
                            }
                            "private/order" => {
                                let received_at_secs = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .expect("system time is after unix epoch")
                                    .as_secs();
                                state.submitted_orders.lock().await.push(params);
                                state
                                    .submitted_order_received_at_secs
                                    .lock()
                                    .await
                                    .push(received_at_secs);
                                ws_reply(id, &state.order_reply, || {
                                    json!({"result": {"order": sample_order_json()}})
                                })
                                .await
                            }
                            "private/replace" => {
                                state.replace_orders.lock().await.push(params.clone());
                                ws_reply(id, &state.replace_reply, || {
                                    let label = params
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .unwrap_or("STRAT-O-1");
                                    let order_id_to_cancel = params
                                        .get("order_id_to_cancel")
                                        .and_then(Value::as_str)
                                        .unwrap_or("ord-stale-1");
                                    json!({
                                        "result": {
                                            "order": order_json_with(
                                                "ord-replaced-1",
                                                label,
                                                "buy",
                                                "ETH-PERP",
                                                1_700_000_001_000_i64,
                                                "open",
                                            ),
                                            "cancelled_order": order_json_with(
                                                order_id_to_cancel,
                                                label,
                                                "buy",
                                                "ETH-PERP",
                                                1_700_000_000_000_i64,
                                                "cancelled",
                                            ),
                                        }
                                    })
                                })
                                .await
                            }
                            "private/cancel" => {
                                state.cancelled_orders.lock().await.push(params);
                                ws_reply(id, &state.cancel_reply, || json!({"result": {}})).await
                            }
                            "private/cancel_trigger_order" => {
                                state
                                    .cancelled_trigger_orders
                                    .lock()
                                    .await
                                    .push(params.clone());
                                ws_reply(id, &state.cancel_trigger_reply, || {
                                    json!({
                                        "result": trigger_order_json_with(
                                            params
                                                .get("order_id")
                                                .and_then(Value::as_str)
                                                .unwrap_or("trig-mock-1"),
                                            "STRAT-TRIGGER-1",
                                            "buy",
                                            "ETH-PERP",
                                            1_700_000_002_000_i64,
                                            "market",
                                            "cancelled",
                                            "3500",
                                            "3450",
                                            "mark",
                                            "stoploss",
                                        )
                                    })
                                })
                                .await
                            }
                            "private/cancel_by_instrument" => {
                                state
                                    .cancel_by_instrument_calls
                                    .lock()
                                    .await
                                    .push(params);
                                ws_reply(id, &state.cancel_by_instrument_reply, || {
                                    json!({"result": {"cancelled_orders": 1}})
                                })
                                .await
                            }
                            "private/cancel_by_label" => {
                                let count = cancel_label_orders(&state, &params).await;
                                state.cancelled_labels.lock().await.push(params);
                                ws_reply(id, &state.cancel_by_label_reply, || {
                                    json!({"result": {"cancelled_orders": count}})
                                })
                                .await
                            }
                            "private/cancel_all" => {
                                state.cancel_all_calls.lock().await.push(params);
                                json!({"id": id, "result": {}})
                            }
                            _ => json!({"id": id, "result": {}}),
                        };

                        if matches!(method, "private/order" | "private/replace")
                            && let Some(order) = reply.pointer_mut("/result/order")
                            && order.get("nonce") == Some(&json!("1"))
                        {
                            order["nonce"] = request_nonce.clone().unwrap();
                        }

                        if matches!(method, "private/order" | "private/replace") {
                            record_native_orders(&state, &reply).await;
                        }

                        if method == "private/replace"
                            && let Some(mut notification) = state
                                .replace_notification_before_reply
                                .lock()
                                .await
                                .take()
                        {
                            if let Some(orders) = notification.pointer_mut("/params/data").and_then(Value::as_array_mut) {
                                for order in orders {
                                    if order.get("order_status").is_some() && order.get("nonce") == Some(&json!("1")) {
                                        order["nonce"] = request_nonce.clone().unwrap();
                                    }
                                }
                            }
                            record_native_orders(&state, &notification).await;
                            if socket
                                .send(Message::Text(notification.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }

                        if method == "private/order"
                            && let Some(mut notification) = state.order_notification_before_reply.lock().await.take()
                        {
                            if let Some(orders) = notification.pointer_mut("/params/data").and_then(Value::as_array_mut) {
                                for order in orders {
                                    if order.get("order_status").is_some() && order.get("nonce") == Some(&json!("1")) {
                                        order["nonce"] = request_nonce.clone().unwrap();
                                    }
                                }
                            }
                            if socket.send(Message::Text(notification.to_string().into())).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }

                        if matches!(method, "private/order" | "private/replace") {
                            tokio::time::sleep(*state.write_reply_delay.lock().await).await;
                        }

                        if socket
                            .send(Message::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if method == "subscribe"
                            && state.disconnect_after_subscribe.swap(false, Ordering::SeqCst)
                        {
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            notif = recv_notification(&mut notification_rx) => {
                let Some(notif) = notif else { continue };
                record_native_orders(&state, &notif).await;
                if socket
                    .send(Message::Text(notif.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    state.connection_count.fetch_sub(1, Ordering::SeqCst);
}

async fn cancel_label_orders(state: &WsState, params: &Value) -> i64 {
    let mut orders = state.label_open_orders.lock().await;

    let Some(orders) = orders.as_mut() else {
        return 1;
    };

    let instrument = params["instrument_name"].as_str();
    let before = orders.len();
    orders.retain(|order| {
        order["label"] != params["label"]
            || instrument.is_some_and(|name| order["instrument_name"] != name)
    });

    instrument.map_or(-1, |_| i64::try_from(before - orders.len()).unwrap())
}

async fn record_native_orders(state: &WsState, frame: &Value) {
    let mut orders = Vec::new();
    if let Some(order) = frame.pointer("/result/order") {
        orders.push(order);
    }

    if let Some(order) = frame.pointer("/result/cancelled_order") {
        orders.push(order);
    }

    if let Some(order) = frame
        .get("result")
        .filter(|value| value.get("order_id").is_some())
    {
        orders.push(order);
    }

    if let Some(rows) = frame.pointer("/params/data").and_then(Value::as_array) {
        orders.extend(rows.iter().filter(|row| row.get("order_status").is_some()));
    }

    let mut native = state.native_orders.lock().await;

    for order in orders {
        if let Some(id) = order["order_id"].as_str() {
            let timestamp = order["last_update_timestamp"].as_i64().unwrap_or_default();
            if native.get(id).is_none_or(|current| {
                current["last_update_timestamp"]
                    .as_i64()
                    .unwrap_or_default()
                    <= timestamp
            }) {
                native.insert(id.to_string(), order.clone());
            }
        }
    }
}

async fn recv_notification(
    rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<Value>>,
) -> Option<Value> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Builds a JSON-RPC reply for a captured `private/*` frame: the injected reply
/// body merged with `id` when set, otherwise the default success result.
async fn ws_reply(
    id: u64,
    injected: &Arc<tokio::sync::Mutex<Option<Value>>>,
    default: impl FnOnce() -> Value,
) -> Value {
    let mut reply = injected.lock().await.clone().unwrap_or_else(default);
    if let Value::Object(map) = &mut reply {
        map.insert("id".to_string(), json!(id));
    }

    reply
}

async fn start_ws_server(state: WsState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/ws", get(handle_ws_upgrade))
        .route("/health", get(handle_rest_health))
        .with_state(state);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_http_health(addr).await;
    addr
}

fn rest_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

fn ws_url(addr: SocketAddr) -> String {
    format!("ws://{addr}/ws")
}

fn sample_instrument_json() -> Value {
    json!({
        "amount_step": "0.001",
        "base_asset_address": "0x000000000000000000000000000000000000abcd",
        "base_asset_sub_id": "42",
        "base_currency": "ETH",
        "base_fee": "0",
        "instrument_name": "ETH-PERP",
        "instrument_type": "perp",
        "is_active": true,
        "maker_fee_rate": "0.0001",
        "mark_price_fee_rate_cap": null,
        "maximum_amount": "1000",
        "minimum_amount": "0.001",
        "option_details": null,
        "perp_details": {
            "aggregate_funding": "0",
            "funding_rate": "0",
            "index": "ETH-USD",
            "max_rate_per_hour": "0.01",
            "min_rate_per_hour": "-0.01",
            "static_interest_rate": "0",
        },
        "quote_currency": "USDC",
        "scheduled_activation": 0,
        "scheduled_deactivation": 32_503_680_000_000_i64,
        "taker_fee_rate": "0.0005",
        "tick_size": "0.01",
    })
}

fn sample_ticker_json(instrument_name: &str, timestamp_ms: i64) -> Value {
    json!({
        "instrument_name": instrument_name,
        "best_ask_amount": "1.0",
        "best_ask_price": "3501.00",
        "best_bid_amount": "1.0",
        "best_bid_price": "3500.00",
        "funding_rate": "0",
        "index_price": "3500",
        "mark_price": "3500",
        "max_price": "5000",
        "min_price": "1",
        "timestamp": timestamp_ms,
    })
}

fn option_instrument_json(instrument_name: &str, option_type: &str, strike: &str) -> Value {
    json!({
        "amount_step": "0.01",
        "base_asset_address": "0x0000000000000000000000000000000000000001",
        "base_asset_sub_id": "12345",
        "base_currency": "ETH",
        "base_fee": "1",
        "instrument_name": instrument_name,
        "instrument_type": "option",
        "is_active": true,
        "maker_fee_rate": "0",
        "mark_price_fee_rate_cap": null,
        "maximum_amount": "100",
        "minimum_amount": "0.01",
        "option_details": {
            "expiry": 1_782_000_000_i64,
            "index": "ETH-USD",
            "option_type": option_type,
            "settlement_price": null,
            "strike": strike,
        },
        "perp_details": null,
        "quote_currency": "USDC",
        "scheduled_activation": 1_700_000_000_i64,
        "scheduled_deactivation": 1_782_000_000_i64,
        "taker_fee_rate": "0.001",
        "tick_size": "1",
    })
}

fn spot_instrument_json(instrument_name: &str) -> Value {
    json!({
        "amount_step": "0.01",
        "base_asset_address": "0x41675b7746AE0E464f2594d258CF399c392A179C",
        "base_asset_sub_id": "0",
        "base_currency": "ETH",
        "base_fee": "0",
        "instrument_name": instrument_name,
        "instrument_type": "erc20",
        "is_active": true,
        "maker_fee_rate": "0",
        "mark_price_fee_rate_cap": null,
        "maximum_amount": "10000",
        "minimum_amount": "0.1",
        "option_details": null,
        "perp_details": null,
        "quote_currency": "USDC",
        "scheduled_activation": 0,
        "scheduled_deactivation": 32_503_680_000_000_i64,
        "taker_fee_rate": "0",
        "tick_size": "0.1",
    })
}

fn sample_order_json() -> Value {
    json!({
        "amount": "1",
        "average_price": "3500",
        "cancel_reason": "",
        "creation_timestamp": 1_700_000_000_000_i64,
        "direction": "buy",
        "filled_amount": "0",
        "instrument_name": "ETH-PERP",
        "is_transfer": false,
        "label": "STRAT-O-1",
        "last_update_timestamp": 1_700_000_001_000_i64,
        "limit_price": "3500",
        "max_fee": "1",
        "mmp": false,
        "nonce": "1",
        "order_fee": "0",
        "order_id": "ord-mock-1",
        "order_status": "open",
        "order_type": "limit",
        "signature": "0x00",
        "signature_expiry_sec": 1_700_000_900,
        "signer": "0xsigner",
        "subaccount_id": TEST_SUBACCOUNT,
        "time_in_force": "gtc",
    })
}

fn order_json_with(
    order_id: &str,
    label: &str,
    direction: &str,
    instrument_name: &str,
    last_update_ms: i64,
    status: &str,
) -> Value {
    json!({
        "amount": "1",
        "average_price": "3500",
        "cancel_reason": "",
        "creation_timestamp": 1_700_000_000_000_i64,
        "direction": direction,
        "filled_amount": "0",
        "instrument_name": instrument_name,
        "is_transfer": false,
        "label": label,
        "last_update_timestamp": last_update_ms,
        "limit_price": "3500",
        "max_fee": "1",
        "mmp": false,
        "nonce": "1",
        "order_fee": "0",
        "order_id": order_id,
        "order_status": status,
        "order_type": "limit",
        "signature": "0x00",
        "signature_expiry_sec": 1_700_000_900,
        "signer": "0xsigner",
        "subaccount_id": TEST_SUBACCOUNT,
        "time_in_force": "gtc",
    })
}

#[expect(clippy::too_many_arguments)]
fn trigger_order_json_with(
    order_id: &str,
    label: &str,
    direction: &str,
    instrument_name: &str,
    last_update_ms: i64,
    order_type: &str,
    status: &str,
    limit_price: &str,
    trigger_price: &str,
    trigger_price_type: &str,
    trigger_type: &str,
) -> Value {
    json!({
        "amount": "1",
        "average_price": "0",
        "cancel_reason": "",
        "creation_timestamp": 1_700_000_000_000_i64,
        "direction": direction,
        "filled_amount": "0",
        "instrument_name": instrument_name,
        "is_transfer": false,
        "label": label,
        "last_update_timestamp": last_update_ms,
        "limit_price": limit_price,
        "max_fee": "1",
        "mmp": false,
        "nonce": "1",
        "order_fee": "0",
        "order_id": order_id,
        "order_status": status,
        "order_type": order_type,
        "signature": "0x00",
        "signature_expiry_sec": 1_702_678_400,
        "signer": "0xsigner",
        "subaccount_id": TEST_SUBACCOUNT,
        "time_in_force": "gtc",
        "trigger_price": trigger_price,
        "trigger_price_type": trigger_price_type,
        "trigger_type": trigger_type,
    })
}

fn sample_trade_json(trade_id: &str, order_id: &str, instrument_name: &str) -> Value {
    trade_json_with_label(trade_id, order_id, instrument_name, "STRAT-O-1")
}

fn trade_json_with_label(
    trade_id: &str,
    order_id: &str,
    instrument_name: &str,
    label: &str,
) -> Value {
    json!({
        "direction": "buy",
        "index_price": "3500",
        "instrument_name": instrument_name,
        "is_transfer": false,
        "label": label,
        "liquidity_role": "taker",
        "mark_price": "3500",
        "order_id": order_id,
        "quote_id": null,
        "realized_pnl": "0",
        "subaccount_id": TEST_SUBACCOUNT,
        "timestamp": 1_700_000_002_000_i64,
        "trade_amount": "1",
        "trade_fee": "0.5",
        "trade_id": trade_id,
        "trade_price": "3505",
        "tx_hash": "0xabc",
        "batch_status": "Settled",
        "wallet": "0xwallet",
    })
}

fn sample_position_json(instrument_name: &str, amount: &str) -> Value {
    json!({
        "amount": amount,
        "average_price": "3500",
        "creation_timestamp": 1_700_000_000_000_i64,
        "cumulative_funding": "0",
        "delta": "1",
        "gamma": "0",
        "index_price": "3500",
        "initial_margin": "100",
        "instrument_name": instrument_name,
        "instrument_type": "perp",
        "leverage": null,
        "liquidation_price": null,
        "maintenance_margin": "50",
        "mark_price": "3500",
        "mark_value": "3500",
        "net_settlements": "0",
        "open_orders_margin": "0",
        "pending_funding": "0",
        "realized_pnl": "0",
        "theta": "0",
        "unrealized_pnl": "0",
        "vega": "0",
    })
}

fn sample_subaccount_json() -> Value {
    json!({
        "collaterals": [{
            "amount": "1000",
            "asset_name": "USDC",
            "asset_type": "erc20",
            "cumulative_interest": "0",
            "currency": "USDC",
            "initial_margin": "100",
            "maintenance_margin": "50",
            "mark_price": "1",
            "mark_value": "1000",
            "pending_interest": "0",
        }],
        "collaterals_initial_margin": "100",
        "collaterals_maintenance_margin": "50",
        "collaterals_value": "1000",
        "currency": ["ETH", "BTC"],
        "failed_to_fetch": false,
        "manager_id": 3,
        "risk_universe_id": 1,
        "mm_credits": "0",
        "projected_margin_change": "0",
        "vault_deposit_holds": [],
        "initial_margin": "100",
        "is_under_liquidation": false,
        "maintenance_margin": "50",
        "margin_type": "SM",
        "open_orders": [],
        "open_orders_margin": "0",
        "positions": [],
        "positions_initial_margin": "0",
        "positions_maintenance_margin": "0",
        "positions_value": "0",
        "subaccount_id": TEST_SUBACCOUNT,
        "subaccount_value": "1000",
    })
}

fn test_config(rest: SocketAddr, ws: SocketAddr) -> DeriveExecutionClientConfig {
    DeriveExecutionClientConfig {
        account_id: AccountId::from("DERIVE-001"),
        wallet_address: Some(TEST_WALLET.to_string()),
        session_key: Some(TEST_SESSION_KEY.into()),
        subaccount_id: Some(TEST_SUBACCOUNT),
        base_url_rest: Some(rest_url(rest).into()),
        base_url_ws: Some(ws_url(ws).into()),
        proxy_url: None,
        environment: DeriveEnvironment::Testnet,
        http_timeout_secs: 5,
        max_retries: 1,
        retry_delay_initial_ms: 50,
        retry_delay_max_ms: 500,
        ws_timeout_secs: Some(30),
        max_fee_per_contract: Some(dec!(1000)),
        transport_backend: TransportBackend::default(),
        domain_separator: Some(TEST_DOMAIN_SEPARATOR.to_string()),
        action_typehash: Some(TEST_ACTION_TYPEHASH.to_string()),
        trade_module_address: Some(TEST_TRADE_MODULE_ADDRESS.to_string()),
        signature_expiry_secs: 600,
        market_order_slippage_bps: 50,
        max_matching_requests_per_second: None,
        max_per_instrument_matching_requests_per_second: None,
        cancel_on_disconnect: false,
        load_ids: None,
        ..Default::default()
    }
}

fn build_core(cache: Rc<RefCell<Cache>>) -> ExecutionClientCore {
    ExecutionClientCore::new(
        TraderId::from("TRADER-001"),
        ClientId::from("DERIVE"),
        *DERIVE_VENUE,
        OmsType::Netting,
        AccountId::from("DERIVE-001"),
        AccountType::Margin,
        None,
        cache,
    )
}

struct TestClient {
    client: DeriveExecutionClient,
    cache: Rc<RefCell<Cache>>,
    rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
}

async fn build_client(rest_state: RestState, ws_state: WsState) -> TestClient {
    build_client_with_config(rest_state, ws_state, None, |config| config).await
}

async fn build_client_with_config(
    rest_state: RestState,
    mut ws_state: WsState,
    registry: Option<&SocketReconnectRegistry>,
    configure: impl FnOnce(DeriveExecutionClientConfig) -> DeriveExecutionClientConfig,
) -> TestClient {
    ws_state.native_orders = rest_state.get_order_responses.clone();
    ws_state.cancel_on_disconnect = rest_state.cancel_on_disconnect.clone();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(tx);

    let cache = Rc::new(RefCell::new(Cache::default()));
    // Pre-register the account so `connect()`'s `await_account_registered`
    // gate resolves immediately; the live runner populates the cache from
    // `refresh_account_state`'s `AccountState` event, but tests drive the
    // emitter directly.
    register_test_account(&cache, AccountId::from("DERIVE-001"));

    let config = configure(test_config(rest_addr, ws_addr));
    let client = || DeriveExecutionClient::new(build_core(cache.clone()), config);
    let mut client = match registry {
        Some(registry) => registry.scope(client),
        None => client(),
    }
    .expect("client creation succeeds");

    // start() installs the freshly-replaced event sender on the emitter, so
    // tests that drain the receiver must call it before any emit_*.
    client.start().expect("start succeeds");
    TestClient { client, cache, rx }
}

fn request_execution_reconnect(registry: &SocketReconnectRegistry) {
    let outcome = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap()
        .request_reconnect();
    assert_eq!(outcome, SocketReconnectRequestOutcome::Accepted);
}

fn register_test_account(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("10000.0 USDC"),
            Money::from("0 USDC"),
            Money::from("10000.0 USDC"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Margin(MarginAccount::new(account_state, true));
    cache.borrow_mut().add_account(account).unwrap();
}

async fn wait_until<F, Fut>(predicate: F, _label: &str)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    wait_until_async(predicate, Duration::from_secs(5)).await;
}

async fn drain_until<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
    label: &str,
) -> ExecutionEvent
where
    F: Fn(&ExecutionEvent) -> bool,
{
    let deadline = Duration::from_secs(5);

    let outcome = tokio::time::timeout(deadline, async {
        loop {
            let event = rx.recv().await?;
            if predicate(&event) {
                return Some(event);
            }
        }
    })
    .await
    .unwrap_or(None);

    match outcome {
        Some(event) => event,
        None => panic!("timeout waiting for: {label}"),
    }
}

/// Drains until `OrderDenied` for `client_order_id`, failing if `OrderSubmitted`
/// for the same order arrives first.
async fn drain_denied_without_submitted(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    client_order_id: &ClientOrderId,
) -> ExecutionEvent {
    let deadline = Duration::from_secs(5);

    let outcome = tokio::time::timeout(deadline, async {
        loop {
            let event = rx.recv().await?;
            if let ExecutionEvent::Order(OrderEventAny::Submitted(submitted)) = &event
                && submitted.client_order_id == *client_order_id
            {
                panic!("OrderSubmitted emitted for {client_order_id} before OrderDenied");
            }

            if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = &event
                && denied.client_order_id == *client_order_id
            {
                return Some(event);
            }
        }
    })
    .await
    .unwrap_or(None);

    match outcome {
        Some(event) => event,
        None => panic!("timeout waiting for OrderDenied for {client_order_id}"),
    }
}

fn build_limit_order(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    price: Price,
    quantity: Quantity,
) -> OrderAny {
    build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        side,
        price,
        quantity,
        TimeInForce::Gtc,
        false,
    )
}

fn build_limit_order_with_time_in_force(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    price: Price,
    quantity: Quantity,
    time_in_force: TimeInForce,
    post_only: bool,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(quantity)
        .price(price)
        .time_in_force(time_in_force)
        .post_only(post_only)
        .build()
}

fn build_reduce_only_limit_order(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    price: Price,
    quantity: Quantity,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(quantity)
        .price(price)
        .time_in_force(TimeInForce::Ioc)
        .reduce_only(true)
        .build()
}

fn build_market_order(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    quantity: Quantity,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(quantity)
        .build()
}

fn build_stop_market_order(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    trigger_price: Price,
    quantity: Quantity,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(quantity)
        .trigger_price(trigger_price)
        .trigger_type(TriggerType::MarkPrice)
        .build()
}

fn accepted_order(
    mut order: OrderAny,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
) -> OrderAny {
    order
        .apply(OrderEventAny::Accepted(OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            venue_order_id,
            account_id,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            false,
            None,
        )))
        .expect("accept order");
    order
}

fn add_order_to_cache(cache: &Rc<RefCell<Cache>>, order: OrderAny, client_id: Option<ClientId>) {
    cache
        .borrow_mut()
        .add_order(order, None, client_id, false)
        .expect("cache insert");
}

fn build_limit_if_touched_order(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    price: Price,
    trigger_price: Price,
    quantity: Quantity,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::LimitIfTouched)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(quantity)
        .price(price)
        .trigger_price(trigger_price)
        .trigger_type(TriggerType::MarkPrice)
        .build()
}

fn submit_cmd(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::from_order(
        order,
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    )
}

fn make_subscription_frame(channel: &str, data: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "subscription",
        "params": {
            "channel": channel,
            "data": data,
        }
    })
}

#[rstest]
#[case("orders")]
#[case("positions")]
#[case("both")]
#[case("triggers")]
#[tokio::test]
async fn test_connect_observes_native_portfolio_instruments_before_private_stream(
    #[case] source: &str,
    #[values(false, true)] scoped: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut snapshot = sample_subaccount_json();
    if matches!(source, "orders" | "both") {
        snapshot["open_orders"] = json!([sample_order_json()]);
    }

    if matches!(source, "positions" | "both") {
        snapshot["positions"] = json!([sample_position_json("ETH-PERP", "0.75")]);
    }

    if source == "triggers" {
        let mut order = sample_order_json();
        order["order_status"] = json!("untriggered");
        order["trigger_price"] = json!("3600");
        order["trigger_type"] = json!("stoploss");
        order["trigger_price_type"] = json!("mark");
        *rest_state.trigger_orders_response.lock().await =
            json!({"orders": [order], "subaccount_id": TEST_SUBACCOUNT});
    }

    if scoped {
        snapshot["open_orders"]
            .as_array_mut()
            .unwrap()
            .push(order_json_with(
                "excluded-order",
                "EXCLUDED",
                "buy",
                "UNLOADED-PERP",
                1_700_000_001_000,
                "open",
            ));
        snapshot["positions"]
            .as_array_mut()
            .unwrap()
            .push(sample_position_json("UNLOADED-PERP", "1.25"));
    }

    *rest_state.subaccount_response.lock().await = snapshot;

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.load_ids = scoped.then(|| vec![InstrumentId::from("ETH-PERP.DERIVE")]);
            config
        })
        .await;

    let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(data_tx);

    // Hold the definition out of the cache, as LiveNode does until connect returns
    let observed = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(tc.client.connect(), async {
            let event = data_rx.recv().await.unwrap();
            let before_stream = ws_state.login_frames.lock().await.is_empty();
            (event, before_stream)
        })
    })
    .await;

    tc.client.disconnect().await.unwrap();
    let (connected, (event, before_stream)) =
        observed.expect("connect must not wait for the held definition");
    connected.unwrap();

    let DataEvent::Data(Data::Instrument(instrument)) = event else {
        panic!("Expected required instrument definition");
    };

    assert!(before_stream);
    assert_eq!(instrument.id(), InstrumentId::from("ETH-PERP.DERIVE"));
    assert_eq!(
        (instrument.price_precision(), instrument.size_precision()),
        (2, 3)
    );
    assert_eq!(
        instrument.info().unwrap().get_str("instrument_name"),
        Some("ETH-PERP")
    );
    let definitions = rest_state.get_instrument_calls.lock().await.clone();
    assert_eq!(definitions, vec![json!({"instrument_name": "ETH-PERP"})]);
    assert_eq!(rest_state.get_subaccount_calls.lock().await.len(), 2);
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);
    assert!(data_rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_connect_emits_portfolio_instruments_found_after_private_subscription() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut snapshot = sample_subaccount_json();
    snapshot["positions"] = json!([sample_position_json("ETH-PERP", "0.75")]);
    *rest_state.subaccount_response.lock().await = snapshot.clone();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(data_tx);
    let subscription = ws_state.subscribe_status.lock().await;

    let (connected, ()) = tokio::join!(tc.client.connect(), async {
        wait_until(
            || async { ws_state.subscribe_frames.lock().await.len() == 1 },
            "private subscription awaiting confirmation",
        )
        .await;
        snapshot["positions"]
            .as_array_mut()
            .unwrap()
            .push(sample_position_json("BTC-PERP", "0.5"));
        *rest_state.subaccount_response.lock().await = snapshot;
        drop(subscription);
    });
    connected.unwrap();
    tc.client.disconnect().await.unwrap();

    let mut emitted = Vec::new();

    while let Ok(event) = data_rx.try_recv() {
        let DataEvent::Data(Data::Instrument(instrument)) = event else {
            panic!("Expected required instrument definition");
        };

        emitted.push(instrument.id());
    }

    assert_eq!(
        emitted,
        vec![
            InstrumentId::from("ETH-PERP.DERIVE"),
            InstrumentId::from("BTC-PERP.DERIVE"),
        ]
    );
    let definitions = rest_state.get_instrument_calls.lock().await.clone();
    assert_eq!(
        definitions,
        vec![
            json!({"instrument_name": "ETH-PERP"}),
            json!({"instrument_name": "BTC-PERP"}),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_connect_refreshes_account_after_private_subscription_confirmation() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    let subscription = ws_state.subscribe_status.lock().await;
    let clock = get_atomic_clock_realtime();
    let ts_started = clock.get_time_ns();

    let (connected, ()) = tokio::join!(tc.client.connect(), async {
        wait_until(
            || async { ws_state.subscribe_frames.lock().await.len() == 1 },
            "private subscription awaiting confirmation",
        )
        .await;
        let mut snapshot = sample_subaccount_json();
        snapshot["collaterals"][0]["amount"] = json!("1250");
        snapshot["collaterals"][0]["mark_value"] = json!("1250");
        snapshot["collaterals_value"] = json!("1250");
        *rest_state.subaccount_response.lock().await = snapshot;
        drop(subscription);
    });
    connected.unwrap();
    let ts_connected = clock.get_time_ns();
    tc.client.disconnect().await.unwrap();

    let mut accounts = Vec::new();

    while let Ok(event) = tc.rx.try_recv() {
        if let ExecutionEvent::Account(state) = event {
            accounts.push(state);
        }
    }

    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0].account_id, AccountId::from("DERIVE-001"));
    assert_eq!(accounts[0].balances[0].total.as_decimal(), dec!(1000));
    assert_eq!(accounts[0].balances[0].total.currency, Currency::USDC());
    assert_eq!(accounts[1].account_id, AccountId::from("DERIVE-001"));
    assert_eq!(accounts[1].balances[0].total.as_decimal(), dec!(1250));
    assert_eq!(accounts[1].balances[0].total.currency, Currency::USDC());
    assert!(accounts.iter().all(|state| {
        state.ts_event >= ts_started
            && state.ts_event <= state.ts_init
            && state.ts_init <= ts_connected
    }));
    assert_eq!(rest_state.get_subaccount_calls.lock().await.len(), 2);
    assert_eq!(ws_state.subscribe_frames.lock().await.len(), 1);
    assert!(ws_state.submitted_orders.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_exec_client_connect_subscribes_private_channels() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();

    let mut tc =
        build_client_with_config(rest_state, ws_state.clone(), Some(&registry), |config| {
            config
        })
        .await;

    tc.client.connect().await.expect("connect succeeds");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe frame received",
    )
    .await;

    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("derive-user-streams");
    let client_id = ClientId::from("DERIVE");
    let handle = registry.handle(client_id, endpoint).unwrap();

    assert_eq!(change.client_id, client_id);
    assert_eq!(change.venue, Some(*DERIVE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    let frames = ws_state.subscribe_frames.lock().await.clone();

    let channels: Vec<String> = frames
        .iter()
        .flat_map(|f| {
            f["params"]["channels"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|c| c.as_str().map(str::to_string))
        .collect();

    assert!(channels.contains(&format!("{TEST_SUBACCOUNT}.orders")));
    assert!(channels.contains(&format!("{TEST_SUBACCOUNT}.trades")));
    assert!(channels.contains(&format!("{TEST_SUBACCOUNT}.balances")));

    tc.client.disconnect().await.expect("disconnect succeeds");
    assert!(registry.handle(client_id, endpoint).is_none());
}

#[rstest]
#[tokio::test]
async fn test_cancel_on_disconnect_confirms_setting_before_execution_login() {
    let rest_state = RestState::default();
    rest_state.get_account_lag_reads.store(2, Ordering::SeqCst);
    let ws_state = WsState::default();

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = true;
            config
        })
        .await;

    tc.client.connect().await.unwrap();
    let connected = tc.client.is_connected();
    tc.client.disconnect().await.unwrap();

    assert!(connected);
    assert_eq!(
        *ws_state.login_cancel_on_disconnect.lock().await,
        vec![false, true]
    );
    assert_eq!(
        *ws_state.request_methods.lock().await,
        vec![
            vec!["public/login", "private/set_cancel_on_disconnect"],
            vec!["public/login", "subscribe"],
        ]
    );
    assert_eq!(
        *rest_state.get_account_calls.lock().await,
        vec![json!({"wallet": TEST_WALLET}); 3]
    );
    assert_eq!(
        *ws_state.cancel_on_disconnect_calls.lock().await,
        vec![
            serde_json::from_str::<Value>(include_str!(
                "../../test_data/common/cancel_on_disconnect_enable_params.json"
            ))
            .unwrap()
        ]
    );
    assert!(rest_state.cancel_on_disconnect.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn test_cancel_on_disconnect_setup_cannot_authorize_pending_order() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = true;
            config.ws_timeout_secs = Some(1);
            config
        })
        .await;

    // Leave the client cache empty so the pending order waits on the instrument lookup
    let definition: DeriveInstrument = serde_json::from_value(sample_instrument_json()).unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.cache.borrow_mut().add_instrument(instrument).unwrap();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("COD-PENDING-1");

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("3100.00"),
        Price::from("3101.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    tc.cache.borrow_mut().add_quote(quote).unwrap();
    let order = build_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.500"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let instrument_reply = rest_state.get_instrument_response.lock().await;
    let account_reply = rest_state.get_account_reply.lock().await;
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    wait_until(
        || async { !rest_state.get_instrument_calls.lock().await.is_empty() },
        "pending order waits for instrument",
    )
    .await;
    let (connected, outcome) = tokio::join!(tc.client.connect(), async {
        wait_until(
            || async { !rest_state.get_account_calls.lock().await.is_empty() },
            "COD setup waits for account confirmation",
        )
        .await;
        drop(instrument_reply);
        let outcome = tokio::select! {
            event = drain_until(
                &mut tc.rx,
                |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
                "pending order authorization outcome",
            ) => Some(event),
            () = wait_until(
                || async { !ws_state.submitted_orders.lock().await.is_empty() },
                "setup must not post pending order",
            ) => None,
        };
        drop(account_reply);
        outcome
    });
    connected.unwrap();
    tc.client.disconnect().await.unwrap();

    let Some(ExecutionEvent::Order(OrderEventAny::Rejected(rejected))) = outcome else {
        panic!("setup connection authorized a pending order");
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason.as_str(),
        "WebSocket execution session is unavailable"
    );
    assert!(ws_state.submitted_orders.lock().await.is_empty());
    assert_eq!(
        *ws_state.request_methods.lock().await,
        vec![
            vec!["public/login", "private/set_cancel_on_disconnect"],
            vec!["public/login", "subscribe"],
        ]
    );
}

#[rstest]
#[case::disabled_wallet(false)]
#[case::enabled_wallet(true)]
#[tokio::test]
async fn test_cancel_on_disconnect_default_preserves_wallet(#[case] enabled: bool) {
    let rest_state = RestState::default();
    rest_state
        .cancel_on_disconnect
        .store(enabled, Ordering::SeqCst);
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;

    tc.client.connect().await.unwrap();
    tc.client.disconnect().await.unwrap();

    assert_eq!(
        *ws_state.login_cancel_on_disconnect.lock().await,
        vec![enabled]
    );
    assert!(ws_state.cancel_on_disconnect_calls.lock().await.is_empty());
    assert!(rest_state.get_account_calls.lock().await.is_empty());
    assert_eq!(
        rest_state.cancel_on_disconnect.load(Ordering::SeqCst),
        enabled
    );
}

#[rstest]
#[case::rejected(include_str!("../../test_data/common/cancel_on_disconnect_scope_error_response.json"))]
#[case::malformed(include_str!("../../test_data/common/cancel_on_disconnect_invalid_response.json"))]
#[tokio::test]
async fn test_cancel_on_disconnect_setup_failure_allows_clean_retry(#[case] reply: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_on_disconnect_reply.lock().await = Some(serde_json::from_str(reply).unwrap());

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = true;
            config
        })
        .await;

    let error = tc.client.connect().await.unwrap_err();
    wait_until(
        || async { ws_state.connection_count.load(Ordering::SeqCst) == 0 },
        "failed startup closes transport",
    )
    .await;

    assert_eq!(
        error.to_string(),
        "failed to enable Derive cancel-on-disconnect"
    );
    assert!(!tc.client.is_connected());
    assert!(ws_state.subscribe_frames.lock().await.is_empty());
    assert!(rest_state.get_account_calls.lock().await.is_empty());
    assert_eq!(ws_state.cancel_on_disconnect_calls.lock().await.len(), 1);

    *ws_state.cancel_on_disconnect_reply.lock().await = None;
    tc.client.connect().await.unwrap();
    let connected = tc.client.is_connected();
    tc.client.disconnect().await.unwrap();

    assert!(connected);
    assert_eq!(
        *ws_state.login_cancel_on_disconnect.lock().await,
        vec![false, false, true]
    );
    assert_eq!(ws_state.cancel_on_disconnect_calls.lock().await.len(), 2);
    assert!(rest_state.cancel_on_disconnect.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn test_cancel_on_disconnect_account_read_failure_keeps_setting_enabled() {
    let rest_state = RestState::default();
    *rest_state.get_account_reply.lock().await = Some(
        serde_json::from_str(include_str!(
            "../../test_data/common/cancel_on_disconnect_invalid_response.json"
        ))
        .unwrap(),
    );
    let ws_state = WsState::default();

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = true;
            config
        })
        .await;

    let error = tc.client.connect().await.unwrap_err();
    wait_until(
        || async { ws_state.connection_count.load(Ordering::SeqCst) == 0 },
        "failed startup closes transport",
    )
    .await;

    assert_eq!(
        error.to_string(),
        "failed to read Derive cancel-on-disconnect setting"
    );
    assert!(!tc.client.is_connected());
    assert!(ws_state.subscribe_frames.lock().await.is_empty());
    assert_eq!(rest_state.get_account_calls.lock().await.len(), 1);
    assert_eq!(ws_state.cancel_on_disconnect_calls.lock().await.len(), 1);
    assert!(rest_state.cancel_on_disconnect.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn test_cancel_on_disconnect_confirmation_timeout_never_opens_execution_socket() {
    let rest_state = RestState::default();
    rest_state
        .get_account_lag_reads
        .store(usize::MAX, Ordering::SeqCst);
    let ws_state = WsState::default();

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = true;
            config.cancel_on_disconnect_confirmation_timeout_secs = 1;
            config
        })
        .await;

    let result = {
        let startup = tokio::time::timeout(Duration::from_secs(5), tc.client.connect());
        tokio::pin!(startup);
        let retry_interval = Duration::from_millis(250);
        let mut observations = tokio::time::interval(Duration::from_millis(10));
        observations.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                result = &mut startup => break result,
                _ = observations.tick() => {}
            }

            let Some(reply_at) = rest_state.get_account_reply_at.lock().await.take() else {
                continue;
            };

            // Count time since the mock prepared the reply toward the retry interval
            tokio::time::pause();
            tokio::time::advance(retry_interval.saturating_sub(reply_at.elapsed())).await;
            tokio::time::resume();
        }
    };

    let error = result
        .expect("confirmation deadline must bound startup")
        .unwrap_err();
    wait_until(
        || async { ws_state.connection_count.load(Ordering::SeqCst) == 0 },
        "setup transport closes",
    )
    .await;

    assert_eq!(
        error.to_string(),
        "Derive cancel-on-disconnect was not confirmed within 1 seconds"
    );
    assert!(!tc.client.is_connected());
    assert_eq!(
        *ws_state.request_methods.lock().await,
        vec![vec!["public/login", "private/set_cancel_on_disconnect"]]
    );
    assert!(ws_state.subscribe_frames.lock().await.is_empty());
    assert!(rest_state.cancel_on_disconnect.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn test_cancel_on_disconnect_execution_login_failure_keeps_setting_enabled() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    ws_state
        .login_failures_after_first
        .store(20, Ordering::SeqCst);

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = true;
            config.ws_timeout_secs = Some(1);
            config
        })
        .await;

    let error = tc.client.connect().await.unwrap_err();
    wait_until(
        || async { ws_state.connection_count.load(Ordering::SeqCst) == 0 },
        "failed execution login closes transport",
    )
    .await;

    assert_eq!(error.to_string(), "failed to connect Derive WebSocket");
    assert!(!tc.client.is_connected());
    assert!(ws_state.subscribe_frames.lock().await.is_empty());
    assert_eq!(ws_state.cancel_on_disconnect_calls.lock().await.len(), 1);
    assert!(rest_state.cancel_on_disconnect.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn test_cancel_on_disconnect_recovery_does_not_repeat_setup() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let registry = SocketReconnectRegistry::default();

    let mut tc = build_client_with_config(
        rest_state.clone(),
        ws_state.clone(),
        Some(&registry),
        |mut config| {
            config.cancel_on_disconnect = true;
            config
        },
    )
    .await;

    let instrument: DeriveInstrument = serde_json::from_value(sample_instrument_json()).unwrap();
    tc.client.cache_instrument(instrument).unwrap();

    tc.client.connect().await.unwrap();
    request_execution_reconnect(&registry);
    drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "COD reconnect mass status",
    )
    .await;

    tc.client.disconnect().await.unwrap();

    assert_eq!(
        *ws_state.login_cancel_on_disconnect.lock().await,
        vec![false, true, true]
    );
    assert_eq!(
        *ws_state.request_methods.lock().await,
        vec![
            vec!["public/login", "private/set_cancel_on_disconnect"],
            vec!["public/login", "subscribe"],
            vec!["public/login", "subscribe"],
        ]
    );
    assert_eq!(ws_state.cancel_on_disconnect_calls.lock().await.len(), 1);
    assert_eq!(rest_state.get_account_calls.lock().await.len(), 1);
    assert!(rest_state.cancel_on_disconnect.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn test_exec_client_connect_fails_when_private_channel_is_rejected() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.subscribe_status.lock().await = Some(HashMap::from([
        (format!("{TEST_SUBACCOUNT}.orders"), "ok".to_string()),
        (
            format!("{TEST_SUBACCOUNT}.trades"),
            "unauthorized".to_string(),
        ),
        (format!("{TEST_SUBACCOUNT}.balances"), "ok".to_string()),
    ]));
    let mut tc = build_client(rest_state, ws_state.clone()).await;

    let err = tc
        .client
        .connect()
        .await
        .expect_err("private subscribe rejection must fail connect");

    let error_chain = format!("{err:#}");
    assert!(error_chain.contains("private WS subscriptions"));
    assert!(error_chain.contains("unauthorized"));
    assert!(!tc.client.is_connected());
    wait_until(
        || {
            let state = ws_state.clone();
            async move { state.connection_count.load(Ordering::SeqCst) == 0 }
        },
        "failed connect tears down WS transport",
    )
    .await;
}

#[rstest]
#[case::recovers(3, false, true)]
#[case::deadline(usize::MAX, false, false)]
#[case::rejected(0, true, false)]
#[tokio::test]
async fn test_exec_client_waits_for_private_session_during_startup(
    #[case] retryable_failures: usize,
    #[case] reject_recovery_login: bool,
    #[case] expect_connected: bool,
) {
    let rest = RestState::default();
    let ws = WsState::default();
    ws.disconnect_after_subscribe.store(true, Ordering::SeqCst);
    ws.login_failures_after_first
        .store(retryable_failures, Ordering::SeqCst);
    ws.reject_next_recovery_login
        .store(reject_recovery_login, Ordering::SeqCst);

    let mut tc = build_client_with_config(rest.clone(), ws.clone(), None, |mut config| {
        config.ws_timeout_secs = Some(4);
        config
    })
    .await;

    let subscribe_reply = ws.subscribe_status.lock().await;

    let interrupt = async {
        wait_until(
            || async { ws.subscribe_frames.lock().await.len() == 1 },
            "initial private subscription in flight",
        )
        .await;
        let portfolio_reply = rest.subaccount_response.lock().await;
        drop(subscribe_reply);
        wait_until(
            || async {
                rest.get_subaccount_calls.lock().await.len() == 2
                    && ws.login_frames.lock().await.len() >= 2
            },
            "subscribed portfolio refresh in flight with recovery login attempted",
        )
        .await;

        drop(portfolio_reply);
    };

    let (result, ()) = tokio::join!(tc.client.connect(), interrupt);
    if expect_connected {
        result.expect("startup must allow the replacement session to recover");
        assert!(tc.client.is_connected());
        assert_eq!(ws.login_frames.lock().await.len(), 5);
        assert_eq!(ws.subscribe_frames.lock().await.len(), 2);
        tc.client.disconnect().await.unwrap();
        return;
    }

    let error = result.expect_err("startup must fail without a usable private session");

    assert_eq!(
        error.to_string(),
        "Derive execution WebSocket session unavailable at startup"
    );
    assert!(!tc.client.is_connected());
    wait_until(
        || async { ws.connection_count.load(Ordering::SeqCst) == 0 },
        "failed startup closes the WebSocket",
    )
    .await;
}

#[rstest]
#[case::sm("SM", 0, false)]
#[case::pm2("PM2", 0, false)]
#[case::retry_exhaustion("SM", 3, false)]
#[case::login_timeout("SM", 1, true)]
#[tokio::test]
async fn test_exec_client_reconnect_refreshes_account_and_submits_mass_status(
    #[case] margin_type: &str,
    #[case] failed_logins: usize,
    #[case] drop_reply: bool,
) {
    let rest_state = RestState::default();
    let mut subaccount = sample_subaccount_json();
    subaccount["margin_type"] = json!(margin_type);
    *rest_state.subaccount_response.lock().await = subaccount;
    let ws_state = WsState::default();
    if drop_reply {
        ws_state
            .drop_next_recovery_login_reply
            .store(true, Ordering::SeqCst);
    } else {
        ws_state
            .login_failures_after_first
            .store(failed_logins, Ordering::SeqCst);
    }

    let registry = SocketReconnectRegistry::default();

    let mut tc = build_report_client_with_config(
        rest_state.clone(),
        ws_state.clone(),
        Some(&registry),
        |mut config| {
            if drop_reply {
                config.ws_timeout_secs = Some(1);
            }

            config
        },
    )
    .await;

    tc.client.connect().await.expect("connect succeeds");
    request_execution_reconnect(&registry);

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "post-reconnect mass status",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::MassStatus(status)) = event {
        assert_eq!(status.client_id, ClientId::from("DERIVE"));
        assert_eq!(status.account_id, AccountId::from("DERIVE-001"));
    } else {
        unreachable!();
    }

    assert!(rest_state.get_subaccount_calls.lock().await.len() >= 2);
    assert!(!rest_state.open_orders_calls.lock().await.is_empty());
    assert!(!rest_state.trigger_orders_calls.lock().await.is_empty());
    assert!(!rest_state.order_history_calls.lock().await.is_empty());
    assert!(!rest_state.trade_history_calls.lock().await.is_empty());
    assert!(!rest_state.positions_calls.lock().await.is_empty());
    assert_eq!(ws_state.login_frames.lock().await.len(), 2 + failed_logins);
    assert_eq!(ws_state.subscribe_frames.lock().await.len(), 2);
    let authenticated_session = vec!["public/login", "subscribe"];
    let mut expected = vec![authenticated_session.clone()];
    if failed_logins > 0 {
        expected.push(vec!["public/login"; failed_logins]);
    }

    expected.push(authenticated_session);
    assert_eq!(*ws_state.request_methods.lock().await, expected);

    for frame in ws_state.subscribe_frames.lock().await.iter() {
        let mut channels: Vec<String> =
            serde_json::from_value(frame["params"]["channels"].clone()).unwrap();
        channels.sort();
        assert_eq!(
            channels,
            vec![
                format!("{TEST_SUBACCOUNT}.balances"),
                format!("{TEST_SUBACCOUNT}.orders"),
                format!("{TEST_SUBACCOUNT}.trades"),
            ]
        );
    }

    assert!(tc.client.is_connected());

    tc.client.disconnect().await.expect("disconnect succeeds");
}

#[rstest]
#[case::bounded(Some(10_080))]
#[case::covers_gap(Some(0))]
#[case::unbounded(None)]
#[tokio::test]
async fn test_reconnect_uses_startup_mass_status_lookback(#[case] lookback_mins: Option<u64>) {
    let rest = RestState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(
        rest.clone(),
        WsState::default(),
        Some(&registry),
        |config| config,
    )
    .await;
    let instrument = serde_json::from_value(sample_instrument_json()).unwrap();
    tc.client.cache_instrument(instrument).unwrap();
    let (time_sender, mut time_events) = tokio::sync::mpsc::unbounded_channel();
    set_time_event_sender(Arc::new(ReconciliationTimeSender(time_sender)));
    let connect_started = get_atomic_clock_realtime().get_time_ns();
    tc.client.connect().await.unwrap();

    let startup = tc
        .client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    tc.client.generate_mass_status(None).await.unwrap().unwrap();
    let requested_at = get_atomic_clock_realtime().get_time_ns();
    let outcome = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap()
        .request_reconnect();
    assert_eq!(outcome, SocketReconnectRequestOutcome::Accepted);

    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                message = time_events.recv() => assert!(message.unwrap().dispatch()),
                event = tc.rx.recv() => {
                    if let Some(ExecutionEvent::Report(ExecutionReport::MassStatus(status))) = event {
                        break status;
                    }
                }
            }
        }
    }).await.expect("reconnect mass status");

    tc.client.disconnect().await.unwrap();

    let expected_start = lookback_mins.map(|mins| {
        if mins == 0 {
            let start = event.lookback_start().expect("outage cutoff");
            let history_overlap = DurationNanos::from_mins(1);
            assert!(
                (connect_started.saturating_sub(history_overlap)
                    ..=requested_at.saturating_sub(history_overlap))
                    .contains(&start)
            );
            start
        } else {
            event.ts_init.saturating_sub(DurationNanos::from_mins(mins))
        }
    });

    let expected_timestamps = [startup.lookback_start(), None, expected_start]
        .map(|start| start.map(|ts| json!(ts.as_millis())));

    assert!(event.ts_init > startup.ts_init);
    assert_eq!(event.lookback_start(), expected_start);
    assert!(event.reports_complete());
    assert_eq!(event.order_reports().len(), 1);
    assert_eq!(
        event.order_reports()[&VenueOrderId::from("ord-mock-1")].order_status,
        OrderStatus::Accepted
    );

    for calls in [&rest.order_history_calls, &rest.trade_history_calls] {
        let calls = calls.lock().await;
        assert_eq!(calls.len(), expected_timestamps.len());

        for (call, expected) in calls.iter().zip(&expected_timestamps) {
            assert_eq!(call.get("from_timestamp"), expected.as_ref());
        }
    }

    for calls in [&rest.open_orders_calls, &rest.positions_calls] {
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 3);
        assert!(
            calls
                .iter()
                .all(|call| call.get("from_timestamp").is_none())
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_reconnect_uses_lookback_supplied_during_account_refresh() {
    let rest = RestState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc =
        build_client_with_config(rest.clone(), WsState::default(), Some(&registry), |c| c).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    let initial_reads = rest.get_subaccount_calls.lock().await.len();
    let account_response = rest.subaccount_response.lock().await;
    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { rest.get_subaccount_calls.lock().await.len() == initial_reads + 1 },
        "recovery account refresh in flight",
    )
    .await;

    tc.client
        .generate_mass_status(Some(10_080))
        .await
        .unwrap()
        .unwrap();
    drop(account_response);

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "reconnect mass status",
    )
    .await;

    tc.client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::MassStatus(status)) = event else {
        unreachable!()
    };

    let start = status
        .ts_init
        .saturating_sub(DurationNanos::from_mins(10_080));
    assert_eq!(status.lookback_start(), Some(start));

    for calls in [&rest.order_history_calls, &rest.trade_history_calls] {
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["from_timestamp"], json!(start.as_millis()));
    }
}

#[derive(Debug)]
struct ReconnectWarnings(std::sync::Mutex<Vec<String>>);

impl ReconnectWarnings {
    async fn capture() -> (&'static Self, tokio::sync::MutexGuard<'static, ()>) {
        static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        static WARNINGS: ReconnectWarnings = ReconnectWarnings(std::sync::Mutex::new(Vec::new()));
        let guard = SERIAL.lock().await;
        INSTALLED.call_once(|| {
            log::set_logger(&WARNINGS).unwrap();
            log::set_max_level(log::LevelFilter::Warn);
        });

        WARNINGS.0.lock().unwrap().clear();
        (&WARNINGS, guard)
    }
}

impl log::Log for ReconnectWarnings {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let message = record.args().to_string();
            if message.starts_with("Derive post-reconnect recovery failed:") {
                self.0.lock().unwrap().push(message);
            }
        }
    }

    fn flush(&self) {}
}

#[rstest]
#[case::positions_failure("positions", "failed to fetch Derive positions: JSON-RPC error -32602")]
#[case::open_orders_failure(
    "open_orders",
    "failed to fetch Derive active orders: JSON-RPC error -32602"
)]
#[case::trigger_orders_failure(
    "trigger_orders",
    "failed to fetch Derive active orders: JSON-RPC error -32602"
)]
#[case::lost_records("lost_records", "incomplete Derive report coverage")]
#[tokio::test]
async fn test_bounded_reconnect_rejects_incomplete_snapshot(
    #[case] source: &str,
    #[case] expected_reason: &str,
) {
    let (warnings, _guard) = ReconnectWarnings::capture().await;
    let rest = RestState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(
        rest.clone(),
        WsState::default(),
        Some(&registry),
        |config| config,
    )
    .await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    tc.client
        .generate_mass_status(Some(10_080))
        .await
        .unwrap()
        .unwrap();

    let error = json!({"error": {"code": -32602, "message": "credential-shaped test payload"}});
    match source {
        "positions" => *rest.positions_response.lock().await = error,
        "open_orders" => *rest.open_orders_response.lock().await = error,
        "trigger_orders" => *rest.trigger_orders_response.lock().await = error,
        "lost_records" => {
            *rest.trade_history_response.lock().await = json!({
                "trades": [sample_trade_json("", "ord-mock-1", "ETH-PERP")],
                "pagination": {"count": 1, "num_pages": 1},
                "subaccount_id": TEST_SUBACCOUNT,
            });
        }
        _ => unreachable!(),
    }

    let outcome = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap()
        .request_reconnect();
    assert_eq!(outcome, SocketReconnectRequestOutcome::Accepted);
    let expected = format!("Derive post-reconnect recovery failed: {expected_reason}");
    wait_until(
        || async {
            warnings
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|warning| warning.starts_with(&expected))
        },
        "reconnect failure",
    )
    .await;

    tc.client.disconnect().await.unwrap();

    assert_eq!(
        warnings
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|warning| warning.starts_with(&expected))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [expected.as_str()]
    );
    assert!(
        !std::iter::from_fn(|| tc.rx.try_recv().ok()).any(|event| matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::MassStatus(_))
        ))
    );
}

#[rstest]
#[case::same_transport(false)]
#[case::rebuilt_transport(true)]
#[tokio::test]
async fn test_incomplete_reconnect_keeps_coverage_for_next_session(#[case] rebuild: bool) {
    let rest = RestState::default();
    let ws = WsState::default();
    let registry = SocketReconnectRegistry::default();
    *rest.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    let mut tc = build_client_with_config(rest.clone(), ws.clone(), Some(&registry), |c| c).await;
    tc.client.connect().await.unwrap();
    tc.client.generate_mass_status(Some(0)).await.unwrap();

    let venue_order_id = VenueOrderId::from("ord-reconnect-unloaded");
    let trade_id = TradeId::from("trade-reconnect-unloaded");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let timestamp = get_atomic_clock_realtime().get_time_ns();
    let timestamp_ms = timestamp.as_millis() as i64;
    let mut order = order_json_with(
        venue_order_id.as_str(),
        "L-RECOVER-METADATA",
        "buy",
        "ETH-PERP",
        timestamp_ms,
        "filled",
    );
    order["creation_timestamp"] = json!(timestamp_ms);
    order["filled_amount"] = json!("1");
    let mut fill = sample_trade_json(trade_id.as_str(), venue_order_id.as_str(), "ETH-PERP");
    fill["timestamp"] = json!(timestamp_ms);
    fill["label"] = order["label"].clone();
    *rest.order_history_response.lock().await = json!({
        "orders": [order],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest.trade_history_response.lock().await = json!({
        "trades": [fill],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });

    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    let is_mass_status = |event: &ExecutionEvent| {
        matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::MassStatus(_))
        )
    };

    let ExecutionEvent::Report(ExecutionReport::MassStatus(first)) =
        drain_until(&mut tc.rx, is_mass_status, "first reconnect reports").await
    else {
        unreachable!()
    };

    assert!(!first.reports_complete());
    assert_eq!(first.fill_reports()[&venue_order_id][0].trade_id, trade_id);
    assert!(tc.cache.borrow().instrument(&instrument_id).is_none());

    let definition = serde_json::from_value(sample_instrument_json()).unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.cache.borrow_mut().add_instrument(instrument).unwrap();
    tc.client.cache_instrument(definition).unwrap();

    if rebuild {
        ws.reject_next_recovery_login.store(true, Ordering::SeqCst);
    }

    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    if rebuild {
        wait_until(
            || async { !tc.client.is_connected() },
            "reconnect login rejected",
        )
        .await;
        tc.client.connect().await.unwrap();
    }

    let ExecutionEvent::Report(ExecutionReport::MassStatus(next)) = drain_until(
        &mut tc.rx,
        is_mass_status,
        "next session recovers incomplete history",
    )
    .await
    else {
        unreachable!()
    };

    tc.client.disconnect().await.unwrap();

    let start = first.lookback_start().unwrap();
    assert!(start <= timestamp);
    assert_eq!(next.lookback_start(), Some(start));
    assert!(next.reports_complete());
    assert_eq!(
        next.order_reports()[&venue_order_id].instrument_id,
        instrument_id
    );
    let fills = &next.fill_reports()[&venue_order_id];
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].trade_id, trade_id);
    assert_eq!(fills[0].instrument_id, instrument_id);

    for calls in [&rest.order_history_calls, &rest.trade_history_calls] {
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1]["from_timestamp"], json!(start.as_millis()));
        assert_eq!(calls[2]["from_timestamp"], json!(start.as_millis()));
    }
}

#[rstest]
#[tokio::test]
async fn test_second_disconnect_supersedes_reconnect_snapshot() {
    let rest = RestState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(
        rest.clone(),
        WsState::default(),
        Some(&registry),
        |config| config,
    )
    .await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    tc.client
        .generate_mass_status(Some(10_080))
        .await
        .unwrap()
        .unwrap();
    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();

    let response = rest.positions_response.lock().await;
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { rest.positions_calls.lock().await.len() == 2 },
        "first reconnect snapshot waiting for positions",
    )
    .await;

    let next_reconnect_at = get_atomic_clock_realtime().get_time_ns();
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { rest.positions_calls.lock().await.len() == 3 },
        "second recovery collects positions while the first response is blocked",
    )
    .await;
    drop(response);

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "latest reconnect mass status",
    )
    .await;

    tc.client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::MassStatus(status)) = event else {
        unreachable!()
    };

    assert!(status.ts_init >= next_reconnect_at);
    assert_eq!(rest.positions_calls.lock().await.len(), 3);
    assert!(
        !std::iter::from_fn(|| tc.rx.try_recv().ok()).any(|event| matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::MassStatus(_))
        ))
    );
}

#[rstest]
#[tokio::test]
async fn test_second_disconnect_discards_superseded_account_refresh() {
    let rest = RestState::default();
    let ws = WsState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(rest.clone(), ws.clone(), Some(&registry), |c| c).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    while tc.rx.try_recv().is_ok() {}
    let initial_reads = rest.get_subaccount_calls.lock().await.len();

    let response = rest.subaccount_response.lock().await;
    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { rest.get_subaccount_calls.lock().await.len() == initial_reads + 1 },
        "first reconnect account refresh in flight",
    )
    .await;

    let replay = ws.subscribe_status.lock().await;
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { ws.subscribe_frames.lock().await.len() == 3 },
        "second reconnect reached subscription replay",
    )
    .await;
    drop(response);

    let premature = tokio::time::timeout(Duration::from_millis(200), tc.rx.recv()).await;
    drop(replay);
    assert!(premature.is_err());
    drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "current recovery account refresh",
    )
    .await;
    drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "current reconnect reconciliation",
    )
    .await;

    tc.client.disconnect().await.unwrap();
    assert_eq!(
        rest.get_subaccount_calls.lock().await.len(),
        initial_reads + 2
    );
}

#[rstest]
#[case::covered(false)]
#[case::outside_load_ids(true)]
#[tokio::test]
async fn test_bounded_reconnect_reports_cached_instrument_flat(#[case] excluded: bool) {
    let registry = SocketReconnectRegistry::default();
    let eth = InstrumentId::from("ETH-PERP.DERIVE");
    let btc = InstrumentId::from("BTC-PERP.DERIVE");
    let account = AccountId::from("DERIVE-001");

    let mut tc = build_client_with_config(
        RestState::default(),
        WsState::default(),
        Some(&registry),
        |mut config| {
            config.load_ids = excluded.then_some(vec![eth]);
            config
        },
    )
    .await;

    let eth_definition = sample_instrument_json();
    let mut btc_definition = eth_definition.clone();
    btc_definition["instrument_name"] = json!("BTC-PERP");
    tc.client
        .cache_instrument(serde_json::from_value(eth_definition).unwrap())
        .unwrap();
    let btc_definition = serde_json::from_value(btc_definition).unwrap();
    let btc_instrument = parse_derive_instrument_any(&btc_definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.client.cache_instrument(btc_definition).unwrap();
    tc.cache
        .borrow_mut()
        .add_instrument(btc_instrument.clone())
        .unwrap();

    let (sender, mut time_events) = tokio::sync::mpsc::unbounded_channel();
    set_time_event_sender(Arc::new(ReconciliationTimeSender(sender)));
    tc.client.connect().await.unwrap();
    tc.client
        .generate_mass_status(Some(10_080))
        .await
        .unwrap()
        .unwrap();

    let order = build_limit_order(
        btc,
        ClientOrderId::from("OLD-BTC-ORDER"),
        OrderSide::Buy,
        Price::from("3500"),
        Quantity::from("1"),
    );

    let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
        &order,
        &btc_instrument,
        Some(TradeId::from("OLD-BTC-FILL")),
        None,
        None,
        None,
        Some(LiquiditySide::Taker),
        Some(Money::zero(Currency::USDC())),
        None,
        Some(account),
    ) else {
        unreachable!()
    };

    let position = Position::new(&btc_instrument, fill);
    tc.cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), time_events.recv())
            .await
            .unwrap()
            .unwrap()
            .dispatch()
    );

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "bounded reconnect mass status",
    )
    .await;

    tc.client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::MassStatus(status)) = event else {
        unreachable!()
    };

    assert!(
        status
            .order_reports()
            .values()
            .all(|order| order.instrument_id == eth)
    );
    assert!(status.fill_reports().is_empty());
    let reports = status.position_reports();
    assert_eq!(reports.len(), if excluded { 1 } else { 2 });

    if excluded {
        assert!(!reports.contains_key(&btc));
    } else {
        let flat = &reports[&btc][0];
        assert_eq!(flat.account_id, account);
        assert_eq!(flat.instrument_id, btc);
        assert_eq!(flat.position_side, PositionSide::Flat);
        assert_eq!(flat.signed_decimal_qty, Decimal::ZERO);
        assert_eq!(flat.ts_init, status.ts_init);
    }
}

#[rstest]
#[tokio::test]
async fn test_second_disconnect_during_cache_snapshot_preserves_recovery() {
    let rest = RestState::default();
    let ws = WsState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(rest.clone(), ws.clone(), Some(&registry), |c| c).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    let (sender, mut time_events) = tokio::sync::mpsc::unbounded_channel();
    set_time_event_sender(Arc::new(ReconciliationTimeSender(sender)));
    tc.client.connect().await.unwrap();
    tc.client
        .generate_mass_status(Some(0))
        .await
        .unwrap()
        .unwrap();
    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();

    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let first_snapshot = tokio::time::timeout(Duration::from_secs(5), time_events.recv())
        .await
        .expect("first recovery requests a cache snapshot")
        .unwrap();

    let replay = ws.subscribe_status.lock().await;
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { ws.subscribe_frames.lock().await.len() == 3 },
        "second reconnect reached subscription replay",
    )
    .await;
    assert!(first_snapshot.dispatch());

    let premature = tokio::time::timeout(Duration::from_millis(200), async {
        while let Some(event) = tc.rx.recv().await {
            if let ExecutionEvent::Report(ExecutionReport::MassStatus(status)) = event {
                return status;
            }
        }

        panic!("execution event stream closed");
    })
    .await;

    let replay_released = get_atomic_clock_realtime().get_time_ns();
    drop(replay);
    assert!(
        premature.is_err(),
        "published recovery before second replay completed"
    );

    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                message = time_events.recv() => assert!(message.unwrap().dispatch()),
                event = tc.rx.recv() => {
                    if let Some(ExecutionEvent::Report(ExecutionReport::MassStatus(status))) = event {
                        break status;
                    }
                }
            }
        }
    }).await.expect("second reconnect publishes recovery");

    tc.client.disconnect().await.unwrap();

    assert!(status.ts_init >= replay_released);
    assert_eq!(rest.positions_calls.lock().await.len(), 2);
}

#[derive(Debug)]
struct ReconciliationTimeSender(tokio::sync::mpsc::UnboundedSender<TimeEventMessage>);

impl TimeEventSender for ReconciliationTimeSender {
    fn send(&self, message: TimeEventMessage) {
        self.0.send(message).unwrap();
    }
}

#[tokio::test]
async fn test_reconnect_refreshes_cached_replacement_after_terminal_eviction() {
    let rest = RestState::default();
    *rest.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    let ws = WsState::default();
    let cid = ClientOrderId::from("RECONNECT-REPLACEMENT");
    let parent = VenueOrderId::from("reconnect-parent");
    let current = VenueOrderId::from("reconnect-current");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let account_id = AccountId::from("DERIVE-001");
    let parent_open = order_json_with(
        parent.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    let mut parent_closed = parent_open.clone();
    parent_closed["order_status"] = json!("cancelled");
    parent_closed["last_update_timestamp"] = json!(1_700_000_002_000_i64);
    let mut child = order_json_with(
        current.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    child["replaced_order_id"] = json!(parent.as_str());
    child["amount"] = json!("2");
    child["limit_price"] = json!("3505");
    *ws.order_reply.lock().await = Some(json!({"result": {"order": parent_open}}));
    *ws.replace_reply.lock().await =
        Some(json!({"result": {"order": child, "cancelled_order": parent_closed}}));
    let registry = SocketReconnectRegistry::default();
    let mut tc =
        build_client_with_config(rest.clone(), ws.clone(), Some(&registry), |config| config).await;
    let raw: DeriveInstrument = serde_json::from_value(sample_instrument_json()).unwrap();
    let instrument = parse_derive_instrument_any(&raw, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.client.cache_instrument(raw).unwrap();
    tc.cache.borrow_mut().add_instrument(instrument).unwrap();
    let (time_sender, mut time_events) = tokio::sync::mpsc::unbounded_channel();
    set_time_event_sender(Arc::new(ReconciliationTimeSender(time_sender)));
    let mut canceled = vec![];

    for index in 0..ORDER_DEDUP_CAPACITY {
        let id = ClientOrderId::from(format!("RECONNECT-EVICT-{index}").as_str());
        let venue_id = VenueOrderId::from(format!("reconnect-evict-{index}").as_str());
        let order = accepted_order(
            build_limit_order(
                instrument_id,
                id,
                OrderSide::Buy,
                Price::from("3500.00"),
                Quantity::from("1.000"),
            ),
            venue_id,
            account_id,
        );
        add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));
        canceled.push(order_json_with(
            venue_id.as_str(),
            id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_003_000,
            "cancelled",
        ));
    }

    tc.client.connect().await.unwrap();
    drain_initial_account_state(&mut tc).await;
    let order = build_limit_order(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let accepted = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "accepted late order",
    )
    .await;

    let ExecutionEvent::Order(accepted) = accepted else {
        unreachable!()
    };

    tc.cache.borrow_mut().update_order(&accepted).unwrap();
    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            Some(parent),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    let updated = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_))),
        "replacement updated",
    )
    .await;

    let ExecutionEvent::Order(updated) = updated else {
        unreachable!()
    };

    tc.cache.borrow_mut().update_order(&updated).unwrap();
    child["order_status"] = json!("cancelled");
    child["cancel_reason"] = json!("user_request");
    child["last_update_timestamp"] = json!(1_700_000_003_000_i64);
    canceled.insert(0, child.clone());
    push_orders_update(&ws, &json!(canceled));

    for _ in 0..canceled.len() {
        let event = drain_until(
            &mut tc.rx,
            |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
            "terminal eviction",
        )
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        tc.cache.borrow_mut().update_order(&event).unwrap();
    }

    *rest.order_history_response.lock().await = json!({"orders": [child], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    let reconnect = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap()
        .request_reconnect();

    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                message = time_events.recv() => assert!(message.unwrap().dispatch()),
                event = tc.rx.recv() => {
                    if let Some(ExecutionEvent::Report(ExecutionReport::MassStatus(status))) = event {
                        break status;
                    }
                }
            }
        }
    }).await.unwrap();

    let reports = event.order_reports();
    let report = reports.get(&current).unwrap();

    let mut expected = OrderStatusReport::new(
        account_id,
        instrument_id,
        Some(cid),
        current,
        Some(OrderSide::Buy),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Canceled,
        Quantity::from("2.000"),
        Quantity::from("0.000"),
        UnixNanos::from(1_700_000_000_000_000_000_u64),
        UnixNanos::from(1_700_000_003_000_000_000_u64),
        report.ts_init,
        Some(report.report_id),
    );

    expected.price = Some(Price::from("3505.00"));
    expected.cancel_reason = Some("user_request".to_string());

    assert_eq!(event.client_id, ClientId::from("DERIVE"));
    assert_eq!(reconnect, SocketReconnectRequestOutcome::Accepted);
    assert_eq!(event.account_id, account_id);
    assert_eq!(event.order_reports().len(), 1);
    assert_eq!(report, &expected);
    assert_eq!(
        tc.cache.borrow().order(&cid).unwrap().venue_order_ids(),
        vec![&parent, &current]
    );
    assert_eq!(ws.login_frames.lock().await.len(), 2);
    assert_eq!(ws.subscribe_frames.lock().await.len(), 2);
    assert_eq!(ws.submitted_orders.lock().await.len(), 1);
    assert_eq!(ws.replace_orders.lock().await.len(), 1);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_failed_initial_login_does_not_start_reconnect_recovery() {
    let rest = RestState::default();
    let ws = WsState::default();
    ws.reject_first_login.store(true, Ordering::SeqCst);
    let mut tc = build_client(rest.clone(), ws.clone()).await;
    let (sender, mut time_events) = tokio::sync::mpsc::unbounded_channel();
    set_time_event_sender(Arc::new(ReconciliationTimeSender(sender)));

    let error = tc.client.connect().await.unwrap_err();
    assert_eq!(error.to_string(), "failed to connect Derive WebSocket");
    assert!(!tc.client.is_connected());

    tc.client.connect().await.unwrap();
    assert!(tc.client.is_connected());
    let premature = tokio::time::timeout(Duration::from_millis(200), time_events.recv()).await;
    tc.client.disconnect().await.unwrap();

    assert!(premature.is_err(), "startup requested a reconnect snapshot");
    assert_eq!(ws.login_frames.lock().await.len(), 2);
    assert_eq!(ws.subscribe_frames.lock().await.len(), 1);
    assert!(rest.order_history_calls.lock().await.is_empty());
    assert!(rest.trade_history_calls.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_reconnect_rebuild_rejects_unsent_modify() {
    let rest = RestState::default();
    let ws = WsState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(rest.clone(), ws.clone(), Some(&registry), |c| c).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("REBUILD-MODIFY");
    let venue_order_id = VenueOrderId::from("ord-rebuild-modify");
    let order_json = order_json_with(
        venue_order_id.as_str(),
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    *rest.open_orders_response.lock().await =
        json!({"orders": [order_json], "subaccount_id": TEST_SUBACCOUNT});
    *rest.get_order_response.lock().await = order_json;
    let definition = serde_json::from_value(sample_instrument_json()).unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.cache.borrow_mut().add_instrument(instrument).unwrap();
    tc.client.cache_instrument(definition).unwrap();
    let order = accepted_order(
        build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        venue_order_id,
        AccountId::from("DERIVE-001"),
    );
    add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));
    tc.client.connect().await.unwrap();

    let command_id = UUID4::new();
    let reads_before = rest.get_order_calls.lock().await.len();
    let response = rest.get_order_response.lock().await;
    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            None,
            Some(Price::from("3505.00")),
            None,
            command_id,
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until(
        || async { rest.get_order_calls.lock().await.len() == reads_before + 1 },
        "modify pre-signing read is in flight",
    )
    .await;

    ws.reject_next_recovery_login.store(true, Ordering::SeqCst);
    let socket = registry
        .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
        .unwrap();
    assert_eq!(
        socket.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until(
        || async { !tc.client.is_connected() },
        "private stream login rejected",
    )
    .await;

    tc.client
        .connect()
        .await
        .expect("rebuild can prime the original order");
    drop(response);
    assert!(tc.client.is_connected());

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_))),
        "unsent modify denied during rebuild",
    )
    .await
    else {
        unreachable!()
    };

    tc.client.disconnect().await.unwrap();

    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.venue_order_id, Some(venue_order_id));
    assert_eq!(denied.causation_id, Some(command_id));
    assert_eq!(denied.reason, "Derive modify stopped before transmission");
    assert!(ws.replace_orders.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_exec_client_rejects_orders_after_terminal_session_failure() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    ws_state
        .reject_next_recovery_login
        .store(true, Ordering::SeqCst);
    let registry = SocketReconnectRegistry::default();
    let mut tc =
        build_client_with_config(rest_state, ws_state.clone(), Some(&registry), |c| c).await;

    tc.client.connect().await.expect("initial connect succeeds");
    request_execution_reconnect(&registry);
    wait_until(
        || async { !tc.client.is_connected() },
        "terminal login rejection disconnects the execution client",
    )
    .await;

    assert!(!tc.client.is_connected());
    wait_until(
        || {
            let state = ws_state.clone();
            async move { state.connection_count.load(Ordering::SeqCst) == 0 }
        },
        "failed session recovery closes transport",
    )
    .await;

    let client_order_id = ClientOrderId::from("SESSION-DOWN");
    let order = build_limit_order(
        InstrumentId::from("ETH-PERP.DERIVE"),
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    tc.client.submit_order(submit_cmd(&order)).unwrap();

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "order rejected while the private session is offline",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
        unreachable!();
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason,
        "WebSocket execution session is unavailable"
    );
    assert_eq!(
        *ws_state.request_methods.lock().await,
        vec![vec!["public/login", "subscribe"], vec!["public/login"]]
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::independent(None, false)]
#[case::oto(Some(ContingencyType::Oto), false)]
#[case::oco(Some(ContingencyType::Oco), false)]
#[case::ouo(Some(ContingencyType::Ouo), false)]
#[case::parent_only(None, true)]
#[tokio::test]
async fn test_submit_order_limit_posts_signed_payload(
    #[values("SM", "PM2")] margin_type: &str,
    #[case] contingency_type: Option<ContingencyType>,
    #[case] parent_only: bool,
) {
    let rest_state = RestState::default();
    let mut subaccount = sample_subaccount_json();
    subaccount["margin_type"] = json!(margin_type);
    *rest_state.subaccount_response.lock().await = subaccount;
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-LIMIT-1");
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3500.00"))
        .time_in_force(TimeInForce::Gtc);

    if let Some(contingency_type) = contingency_type {
        builder
            .contingency_type(contingency_type)
            .linked_order_ids(vec![ClientOrderId::from("MANAGED-SIBLING")]);
    }

    if parent_only {
        builder.parent_order_id(ClientOrderId::from("MANAGED-PARENT"));
    }

    let order = builder.build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    let posts = ws_state.submitted_orders.lock().await;
    let body = &posts[0];
    assert_eq!(body["instrument_name"].as_str(), Some("ETH-PERP"));
    assert_eq!(body["direction"].as_str(), Some("buy"));
    assert_eq!(body["order_type"].as_str(), Some("limit"));
    assert_eq!(body["time_in_force"].as_str(), Some("gtc"));
    assert_eq!(body["label"].as_str(), Some("STRAT-LIMIT-1"));
    assert_eq!(body["limit_price"].as_str(), Some("3500.00"));
    assert_eq!(body["amount"].as_str(), Some("1.000"));
    assert_eq!(body["subaccount_id"].as_u64(), Some(TEST_SUBACCOUNT));
    assert!(body["signature"].as_str().unwrap().starts_with("0x"));
    assert!(body["nonce"].as_str().unwrap().parse::<u64>().unwrap() > 1_700_000_000_000_000_000);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_accepts_signature_ttl_above_minimum() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();

    let mut tc = build_client_with_config(rest_state, ws_state.clone(), None, |mut config| {
        config.signature_expiry_secs = MIN_SIGNATURE_TTL.as_secs() + 1;
        config
    })
    .await;

    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-OK-TTL-1");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    let start_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time is after unix epoch")
        .as_secs() as i64;
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    let posts = ws_state.submitted_orders.lock().await;
    let body = &posts[0];
    let expiry = body["signature_expiry_sec"]
        .as_i64()
        .expect("payload has signature expiry");
    let expected_ttl = (MIN_SIGNATURE_TTL.as_secs() + 1) as i64;
    assert!(
        expiry >= start_secs + expected_ttl - 2 && expiry <= start_secs + expected_ttl + 5,
        "signature expiry must use the configured TTL above the minimum, was {expiry}",
    );
    assert_eq!(body["label"].as_str(), Some("STRAT-OK-TTL-1"));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_preserves_synchronous_fill_with_unknown_order_status() {
    let ws_state = WsState::default();
    let cid = ClientOrderId::from("STRAT-UNKNOWN-STATUS");
    let mut response_order = order_json_with(
        "ord-unknown-status",
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "future-status",
    );
    response_order["amount"] = json!("1");
    *ws_state.order_reply.lock().await = Some(json!({"result": {
        "order": response_order,
        "trades": [trade_json_with_label("trade-unknown-status", "ord-unknown-status", "ETH-PERP", cid.as_str())],
    }}));
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    let order = build_limit_order(
        InstrumentId::from("ETH-PERP.DERIVE"),
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "known synchronous fill",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = event else {
        unreachable!()
    };

    assert_eq!(fill.client_order_id, cid);
    assert_eq!(
        fill.venue_order_id,
        VenueOrderId::from("ord-unknown-status")
    );
    assert_eq!(fill.trade_id, TradeId::from("trade-unknown-status"));
    assert_eq!(fill.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
    assert_eq!(fill.order_type, OrderType::Limit);
    assert_eq!(fill.order_side, OrderSide::Buy);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(fill.last_px, Price::from("3505.00"));
    assert_eq!(fill.commission, Some(Money::from("0.5 USDC")));
    assert_eq!(
        fill.ts_event,
        UnixNanos::from(1_700_000_002_000_000_000_u64)
    );
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 1);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_deeply_paced_submit_builds_signature_after_matching_quota_wait() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // The fixed window is aligned to client construction, so measure from
    // before the build to bound the reset wait.
    let started = std::time::Instant::now();

    let mut tc = build_client_with_config(rest_state, ws_state.clone(), None, |mut config| {
        config.signature_expiry_secs = MIN_SIGNATURE_TTL.as_secs() + 1;
        config.max_matching_requests_per_second = Some(1);
        config
    })
    .await;

    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    for sequence in 0..7 {
        let order = build_limit_order(
            instrument_id,
            ClientOrderId::from(format!("STRAT-PACED-{sequence}")),
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        );
        tc.cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .expect("cache insert");
        tc.client
            .submit_order(submit_cmd(&order))
            .expect("submit Ok");
    }

    // The fixed-window reset departs the last two writes at the ~5s boundary;
    // bound the wait from order submission so it cannot race the reset.
    wait_until_async(
        || {
            let state = ws_state.clone();
            async move { state.submitted_orders.lock().await.len() == 7 }
        },
        Duration::from_secs(15),
    )
    .await;

    let elapsed = started.elapsed();
    let posts = ws_state.submitted_orders.lock().await;
    let received_at_secs = ws_state.submitted_order_received_at_secs.lock().await;

    assert_eq!(posts.len(), 7);
    assert_eq!(received_at_secs.len(), 7);
    assert!(
        elapsed >= Duration::from_secs(4),
        "writes past the five-request burst must wait for the discrete window \
         reset (~5s), elapsed {elapsed:?}",
    );

    for (body, received_at_secs) in posts.iter().zip(received_at_secs.iter()) {
        let expiry_secs = body["signature_expiry_sec"]
            .as_i64()
            .expect("payload has signature expiry");
        let remaining_secs = i128::from(expiry_secs) - i128::from(*received_at_secs);
        assert!(
            remaining_secs >= i128::from(MIN_SIGNATURE_TTL.as_secs()),
            "signature for {} must retain at least the venue minimum after pacing, remaining {remaining_secs} s",
            body["label"],
        );
    }

    drop(received_at_secs);
    drop(posts);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_global_matching_allowance_gates_distinct_instrument_until_window_reset() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // The fixed window is aligned to client construction, so measure from
    // before the build to bound the reset wait.
    let started = std::time::Instant::now();
    let started_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time is after unix epoch")
        .as_secs();
    let mut tc =
        build_client_with_config(rest_state, ws_state.clone(), None, |config| config).await;
    tc.client.connect().await.expect("connect succeeds");

    // Five ETH-PERP writes exhaust the Trader account-wide matching window
    // (and ETH-PERP's own per-instrument window) without touching BTC-PERP's.
    for sequence in 0..5 {
        let order = build_limit_order(
            InstrumentId::from("ETH-PERP.DERIVE"),
            ClientOrderId::from(format!("STRAT-GLOBAL-ETH-{sequence}")),
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        );
        tc.cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .expect("cache insert");
        tc.client
            .submit_order(submit_cmd(&order))
            .expect("submit Ok");
    }

    wait_until_async(
        || {
            let state = ws_state.clone();
            async move { state.submitted_orders.lock().await.len() == 5 }
        },
        Duration::from_secs(10),
    )
    .await;

    // A BTC-PERP write has a fresh per-instrument allowance, but the global
    // bucket is drained: it must wait for the discrete window reset.
    let btc_order = build_limit_order(
        InstrumentId::from("BTC-PERP.DERIVE"),
        ClientOrderId::from("STRAT-GLOBAL-BTC-0"),
        OrderSide::Buy,
        Price::from("50000.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(btc_order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&btc_order))
        .expect("submit Ok");

    wait_until_async(
        || {
            let state = ws_state.clone();
            async move { state.submitted_orders.lock().await.len() == 6 }
        },
        Duration::from_secs(15),
    )
    .await;

    let posts = ws_state.submitted_orders.lock().await;
    let received_at_secs = ws_state.submitted_order_received_at_secs.lock().await;
    assert_eq!(posts.len(), 6);
    assert_eq!(posts[5]["instrument_name"].as_str(), Some("BTC-PERP"));

    let btc_received_secs = received_at_secs[5];
    let eth_received_secs = received_at_secs[..5].to_vec();
    assert!(
        btc_received_secs >= started_secs + 4,
        "global bucket must gate the BTC-PERP write until the ~5s window reset, \
         started {started_secs}, BTC-PERP received {btc_received_secs}",
    );
    assert!(
        eth_received_secs
            .iter()
            .all(|&secs| secs <= btc_received_secs),
        "the five ETH-PERP writes must depart within the first window",
    );
    drop(received_at_secs);
    drop(posts);
    drop(eth_received_secs);

    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(12),
        "smoke bound: the reset wait must be one window, elapsed {elapsed:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::minimum(MIN_SIGNATURE_TTL.as_secs(), "signature_expiry_secs 10s must be greater than the Derive minimum 10s")]
#[case::below_minimum(MIN_SIGNATURE_TTL.as_secs() - 1, "signature_expiry_secs 9s must be greater than the Derive minimum 10s")]
#[case::above_maximum(
    10_368_001,
    "signature_expiry_secs exceeds the Derive maximum of 120 days"
)]
#[case::overflow(i64::MAX as u64, "signature_expiry_secs exceeds the Derive maximum of 120 days")]
#[tokio::test]
async fn test_execution_client_rejects_invalid_signature_ttl_before_bootstrap(
    #[case] signature_expiry_secs: u64,
    #[case] expected: &'static str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;

    let config = DeriveExecutionClientConfig {
        signature_expiry_secs,
        ..test_config(rest_addr, ws_addr)
    };

    let core = build_core(Rc::new(RefCell::new(Cache::default())));

    let error = DeriveExecutionClient::new(core, config).unwrap_err();

    assert_eq!(error.to_string(), expected);
    assert!(rest_state.get_subaccount_calls.lock().await.is_empty());
    assert!(ws_state.request_methods.lock().await.is_empty());
}

#[rstest]
#[case(OrderType::StopMarket, "market", "stoploss", "3582.00")]
#[case(OrderType::StopLimit, "limit", "stoploss", "3555.00")]
#[case(OrderType::MarketIfTouched, "market", "takeprofit", "3582.00")]
#[case(OrderType::LimitIfTouched, "limit", "takeprofit", "3555.00")]
#[tokio::test]
async fn test_submit_trigger_order_posts_v3_order_and_emits_accepted(
    #[case] order_type: OrderType,
    #[case] wire_type: &str,
    #[case] trigger_type: &str,
    #[case] limit_price: &str,
    #[values(false, true)] cancel_on_disconnect: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();

    let mut tc = build_client_with_config(rest_state, ws_state.clone(), None, |mut config| {
        config.cancel_on_disconnect = cancel_on_disconnect;
        config
    })
    .await;

    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-STOP-1");
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("3600.00"))
        .trigger_type(TriggerType::MarkPrice);

    if matches!(order_type, OrderType::StopLimit | OrderType::LimitIfTouched) {
        builder.price(Price::from("3555.00"));
    }

    let order = builder.build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    let start_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time is after unix epoch")
        .as_secs() as i64;
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_trigger_orders.lock().await.is_empty() }
        },
        "trigger private/order posted",
    )
    .await;

    let posts = ws_state.submitted_trigger_orders.lock().await;
    let body = &posts[0];
    assert_eq!(body["instrument_name"].as_str(), Some("ETH-PERP"));
    assert_eq!(body["direction"].as_str(), Some("sell"));
    assert_eq!(body["order_type"].as_str(), Some(wire_type));
    assert_eq!(body["time_in_force"].as_str(), Some("gtc"));
    assert_eq!(body["label"].as_str(), Some("STRAT-STOP-1"));
    assert_eq!(body["limit_price"].as_str(), Some(limit_price));
    assert_eq!(body["amount"].as_str(), Some("1.000"));
    assert_eq!(body["trigger_price"].as_str(), Some("3600.00"));
    assert_eq!(body["trigger_price_type"].as_str(), Some("mark"));
    assert_eq!(body["trigger_type"].as_str(), Some(trigger_type));
    assert_eq!(body["subaccount_id"].as_u64(), Some(TEST_SUBACCOUNT));
    assert_eq!(body["referral_code"], "nautilus");
    assert_eq!(body.get("mmp"), None);
    assert_eq!(body.get("reduce_only"), None);
    assert!(body["nonce"].is_string());
    assert!(body["signature"].as_str().unwrap().starts_with("0x"));
    assert_eq!(body.get("conn_id"), None);
    assert_eq!(body.get("order_id"), None);
    let expiry = body["signature_expiry_sec"]
        .as_i64()
        .expect("trigger payload has signature expiry");
    let expected_ttl = TRIGGER_ORDER_SIGNATURE_TTL.as_secs() as i64;
    assert!(
        expiry >= start_secs + expected_ttl - 2 && expiry <= start_secs + expected_ttl + 5,
        "trigger expiry must be about 31 days from submit time, was {expiry}",
    );
    assert!(
        ws_state.submitted_orders.lock().await.is_empty(),
        "trigger fields distinguish conditional from regular submissions",
    );
    drop(posts);

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id.as_str(), "trig-mock-1");
        assert_eq!(accepted.strategy_id, StrategyId::from("S-1"));
        assert_eq!(accepted.instrument_id, instrument_id);
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(TimeInForce::Gtc, false, "gtc")]
#[case(TimeInForce::Ioc, false, "ioc")]
#[case(TimeInForce::Fok, false, "fok")]
#[case(TimeInForce::Gtc, true, "post_only")]
#[tokio::test]
async fn test_submit_order_posts_supported_time_in_force(
    #[case] time_in_force: TimeInForce,
    #[case] post_only: bool,
    #[case] expected: &str,
    #[values(false, true)] cancel_on_disconnect: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();

    let mut tc = build_client_with_config(rest_state, ws_state.clone(), None, |mut config| {
        config.cancel_on_disconnect = cancel_on_disconnect;
        config
    })
    .await;

    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let post_only_suffix = if post_only { "POST" } else { "NORM" };
    let client_order_id =
        ClientOrderId::from(format!("STRAT-TIF-{time_in_force:?}-{post_only_suffix}"));
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
        time_in_force,
        post_only,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    let posts = ws_state.submitted_orders.lock().await;
    assert_eq!(posts[0]["time_in_force"].as_str(), Some(expected));

    let expected_mmp = if cancel_on_disconnect && time_in_force == TimeInForce::Gtc {
        Some(json!(true))
    } else if post_only {
        Some(json!(false))
    } else {
        None
    };

    assert_eq!(posts[0].get("mmp"), expected_mmp.as_ref());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(OrderType::Limit)]
#[case(OrderType::Market)]
#[case(OrderType::StopMarket)]
#[case(OrderType::StopLimit)]
#[case(OrderType::MarketIfTouched)]
#[case(OrderType::LimitIfTouched)]
#[tokio::test]
async fn test_submit_quote_qty_is_denied_before_submission(
    #[case] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let order = OrderTestBuilder::new(order_type)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(InstrumentId::from("ETH-PERP.DERIVE"))
        .side(side)
        .quantity(Quantity::from("100.000"))
        .quote_quantity(true)
        .price(Price::from("3500.00"))
        .trigger_price(Price::from("3500.00"))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(TimeInForce::Ioc)
        .build();

    if order_type == OrderType::Market {
        let quote = QuoteTick::new(
            order.instrument_id(),
            Price::from("3500.00"),
            Price::from("3501.00"),
            Quantity::from("1.000"),
            Quantity::from("2.000"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        tc.cache.borrow_mut().add_quote(quote).unwrap();
    }

    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));

    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let event = drain_denied_without_submitted(&mut tc.rx, &order.client_order_id()).await;
    tc.client.disconnect().await.unwrap();

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("expected OrderDenied");
    };

    assert_eq!(denied.client_order_id, order.client_order_id());
    assert_eq!(denied.reason.as_str(), "UNSUPPORTED_QUOTE_QUANTITY");
    assert_eq!(rest_state.order_writes.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_trigger_orders.lock().await.len(), 0);
    assert_eq!(ws_state.replace_orders.lock().await.len(), 0);

    while let Ok(event) = tc.rx.try_recv() {
        assert!(!matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
    }
}

#[rstest]
#[case(OrderType::Limit)]
#[case(OrderType::StopMarket)]
#[case(OrderType::StopLimit)]
#[case(OrderType::LimitIfTouched)]
#[tokio::test]
async fn test_submit_display_qty_is_denied_before_submission(
    #[case] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values("0.137", "0.000", "1.237")] display_qty: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let order = OrderTestBuilder::new(order_type)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(InstrumentId::from("ETH-PERP.DERIVE"))
        .side(side)
        .quantity(Quantity::from("1.237"))
        .display_qty(Quantity::from(display_qty))
        .price(Price::from("3500.00"))
        .trigger_price(Price::from("3500.00"))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(TimeInForce::Gtc)
        .build();
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));

    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let event = drain_denied_without_submitted(&mut tc.rx, &order.client_order_id()).await;
    tc.client.disconnect().await.unwrap();

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("expected OrderDenied");
    };

    assert_eq!(order.display_qty(), Some(Quantity::from(display_qty)));
    assert_eq!(denied.trader_id, order.trader_id());
    assert_eq!(denied.strategy_id, order.strategy_id());
    assert_eq!(denied.instrument_id, order.instrument_id());
    assert_eq!(denied.client_order_id, order.client_order_id());
    assert_eq!(
        denied.reason.as_str(),
        "VALIDATION_FAILED: Derive does not support display_qty iceberg instructions"
    );
    assert_eq!(rest_state.order_writes.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_trigger_orders.lock().await.len(), 0);
    assert_eq!(ws_state.replace_orders.lock().await.len(), 0);

    while let Ok(event) = tc.rx.try_recv() {
        assert!(!matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
    }
}

#[tokio::test]
#[ignore = "requires Derive testnet credentials and an isolated live-validation route"]
async fn test_testnet_quote_qty_is_denied_before_submission() {
    let environment = DeriveEnvironment::Testnet;
    let credential = DeriveCredential::resolve(None, None, None, environment).unwrap();
    let credentials =
        DeriveCredentials::new(credential.wallet_address(), credential.session_key()).unwrap();
    let http = DeriveHttpClient::with_credentials(
        urls::rest_url(environment),
        credentials,
        Some(15),
        None,
        None,
    )
    .unwrap();
    let params = DeriveGetSubaccountParams::new(credential.subaccount_id());
    let triggers = DeriveGetTriggerOrdersParams::new(credential.subaccount_id());
    let before = http.get_subaccount(&params).await.unwrap();
    assert!(
        before.open_orders.is_empty(),
        "live validation requires no open orders"
    );
    assert!(
        before.positions.is_empty(),
        "live validation requires no positions"
    );
    assert!(
        http.get_trigger_orders(&triggers)
            .await
            .unwrap()
            .orders
            .is_empty(),
        "live validation requires no trigger orders"
    );
    let definition = http.get_instrument("ETH-PERP").await.unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache.borrow_mut().add_instrument(instrument).unwrap();
    let (balances, margins, _) = parse_derive_subaccount_to_balances(&before).unwrap();

    let state = AccountState::new(
        AccountId::from("DERIVE-001"),
        AccountType::Margin,
        balances,
        margins,
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Margin(MarginAccount::new(state, true));
    cache.borrow_mut().add_account(account).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_exec_event_sender(tx);

    let config = DeriveExecutionClientConfig {
        environment,
        max_fee_per_contract: Some(dec!(1)),
        ..Default::default()
    };

    let mut client = DeriveExecutionClient::new(build_core(cache.clone()), config).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    let mut count = 0;

    for order_type in [
        OrderType::Limit,
        OrderType::Market,
        OrderType::StopMarket,
        OrderType::StopLimit,
        OrderType::MarketIfTouched,
        OrderType::LimitIfTouched,
    ] {
        for side in [OrderSide::Buy, OrderSide::Sell] {
            let order = OrderTestBuilder::new(order_type)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("S-1"))
                .instrument_id(InstrumentId::from("ETH-PERP.DERIVE"))
                .client_order_id(ClientOrderId::from(format!("QUOTE-DENIAL-{count}")))
                .side(side)
                .quantity(Quantity::from("0.001"))
                .quote_quantity(true)
                .price(Price::from("1.00"))
                .trigger_price(Price::from("1.00"))
                .trigger_type(TriggerType::MarkPrice)
                .time_in_force(TimeInForce::Ioc)
                .build();
            add_order_to_cache(&cache, order.clone(), Some(ClientId::from("DERIVE")));
            client.submit_order(submit_cmd(&order)).unwrap();
            let event = drain_denied_without_submitted(&mut rx, &order.client_order_id()).await;

            let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
                panic!("expected OrderDenied");
            };

            assert_eq!(denied.client_order_id, order.client_order_id());
            assert_eq!(denied.reason.as_str(), "UNSUPPORTED_QUOTE_QUANTITY");
            count += 1;
        }
    }

    client.disconnect().await.unwrap();

    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
    }

    let after = http.get_subaccount(&params).await.unwrap();
    assert_eq!(count, 12);
    assert!(
        after.open_orders.is_empty(),
        "live validation leaves no open orders"
    );
    assert!(
        after.positions.is_empty(),
        "live validation leaves no positions"
    );
    assert!(
        http.get_trigger_orders(&triggers)
            .await
            .unwrap()
            .orders
            .is_empty(),
        "live validation leaves no trigger orders"
    );
    println!(
        "Derive testnet: 12 quote-sized orders denied locally; no submitted events, open orders, trigger orders, or positions"
    );
}

#[rstest]
#[case(TimeInForce::Day, false, "UNSUPPORTED_TIME_IN_FORCE: DAY")]
#[case(TimeInForce::Day, true, "UNSUPPORTED_TIME_IN_FORCE: DAY")]
#[case(TimeInForce::Ioc, true, "UNSUPPORTED_TIME_IN_FORCE: IOC")]
#[case(TimeInForce::Fok, true, "UNSUPPORTED_TIME_IN_FORCE: FOK")]
#[tokio::test]
async fn test_submit_order_denies_unsupported_time_in_force_before_posting(
    #[case] time_in_force: TimeInForce,
    #[case] post_only: bool,
    #[case] reason_fragment: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let post_only_suffix = if post_only { "POST" } else { "NORM" };
    let client_order_id = ClientOrderId::from(format!(
        "STRAT-BAD-TIF-{time_in_force:?}-{post_only_suffix}"
    ));
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
        time_in_force,
        post_only,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_denied_without_submitted(&mut tc.rx, &order.client_order_id()).await;
    if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.reason.as_str(), reason_fragment);
    } else {
        unreachable!();
    }

    assert!(
        ws_state.submitted_orders.lock().await.is_empty(),
        "invalid TIF must not post to the venue",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_submit_order_denies_unsupported_order_type_before_posting() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-BAD-TYPE");
    let order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3500.00"))
        .build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_denied_without_submitted(&mut tc.rx, &order.client_order_id()).await;
    if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(
            denied.reason.as_str(),
            "UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT"
        );
    } else {
        unreachable!();
    }

    assert!(
        ws_state.submitted_orders.lock().await.is_empty(),
        "unsupported order type must not post to the venue",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_submit_order_denies_unsupported_trigger_price_type_before_posting() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-BAD-TRIGGER-TYPE");
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("3400.00"))
        .trigger_type(TriggerType::IndexPrice)
        .build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_denied_without_submitted(&mut tc.rx, &order.client_order_id()).await;
    if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(
            denied.reason.as_str(),
            concat!(
                "VALIDATION_FAILED: unsupported trigger price type for Derive: IndexPrice; ",
                "Derive currently accepts only MarkPrice for trigger orders",
            ),
        );
    } else {
        unreachable!();
    }

    assert!(
        ws_state.submitted_orders.lock().await.is_empty(),
        "unsupported trigger price type must not post to the venue",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_market_with_quote_uses_rounded_slippage_bound(
    #[values(false, true)] cancel_on_disconnect: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.cancel_on_disconnect = cancel_on_disconnect;
            config
        })
        .await;

    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MARKET-1");

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("3100.00"),
        Price::from("3101.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    tc.cache
        .borrow_mut()
        .add_quote(quote)
        .expect("quote insert");
    let order = build_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.500"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted for market",
    )
    .await;

    let posts = ws_state.submitted_orders.lock().await;
    let body = &posts[0];
    assert_eq!(body["order_type"].as_str(), Some("market"));
    // Cached ask 3101 * 1.005 = 3116.505, rounded up to 3116.51
    assert_eq!(body["limit_price"].as_str(), Some("3116.51"));
    assert!(rest_state.ticker_calls.lock().await.is_empty());

    assert_eq!(body.get("mmp"), None);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_market_without_quote_is_denied() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MARKET-2");
    let order = build_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.500"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Denied(_))),
        "OrderDenied event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
        assert_eq!(
            denied.reason.as_str(),
            "MARKET_PRICE_UNAVAILABLE: order_type=MARKET, instrument_id=ETH-PERP.DERIVE"
        );
    } else {
        unreachable!();
    }

    assert!(ws_state.submitted_orders.lock().await.is_empty());
    assert!(rest_state.ticker_calls.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_jsonrpc_rejection_emits_order_rejected() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Mock returns a structured JSON-RPC error envelope.
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {"code": -32602, "message": "Invalid params"}
    }));
    let mut tc = build_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-REJECT-1");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "OrderRejected event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event {
        let reason = rejected.reason.as_str();
        assert!(!rejected.due_post_only);
        assert!(
            reason.contains("-32602") && reason.contains("Invalid params"),
            "unexpected reject reason: {reason}",
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(OrderType::StopMarket)]
#[case(OrderType::StopLimit)]
#[case(OrderType::MarketIfTouched)]
#[case(OrderType::LimitIfTouched)]
#[tokio::test]
async fn test_submit_trigger_session_key_expiry_emits_actionable_rejection(
    #[case] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let ws_state = WsState::default();
    let response: Value = serde_json::from_str(include_str!(
        "../../test_data/ws_error_session_key_expiry.json"
    ))
    .unwrap();
    *ws_state.trigger_order_reply.lock().await = Some(response);
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-KEY-EXPIRY");
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("3600.00"))
        .trigger_type(TriggerType::MarkPrice);

    if matches!(order_type, OrderType::StopLimit | OrderType::LimitIfTouched) {
        builder.price(Price::from("3600.00"));
    }

    let order = builder.build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = submit_cmd(&order);
    let command_id = cmd.command_id;
    tc.client.submit_order(cmd).unwrap();
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "expiry rejection",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
        panic!("expected rejection: {event:?}")
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(rejected.instrument_id, instrument_id);
    assert_eq!(rejected.strategy_id, StrategyId::from("S-1"));
    assert_eq!(rejected.trader_id, TraderId::from("TRADER-001"));
    assert_eq!(rejected.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(
        rejected.reason.as_str(),
        "14038: Signature expires at 1796263075s, session key expires at 1793728835s; use a key valid through the signature expiry",
    );
    assert!(!rejected.due_post_only);
    assert!(!rejected.reconciliation);
    assert_eq!(rejected.causation_id, Some(command_id));
    assert_eq!(ws_state.submitted_trigger_orders.lock().await.len(), 1);
    assert!(ws_state.submitted_orders.lock().await.is_empty());
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::ioc(TimeInForce::Ioc, "ioc")]
#[case::fok(TimeInForce::Fok, "fok")]
#[tokio::test]
async fn test_submit_order_no_liquidity_rejects_ioc_and_fok(
    #[case] time_in_force: TimeInForce,
    #[case] wire_time_in_force: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(
        serde_json::from_str(include_str!(
            "../../test_data/common/ws_order_zero_liquidity.json"
        ))
        .unwrap(),
    );
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-ZERO-LIQUIDITY");
    let mut order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3000.00"),
        Quantity::from("0.123"),
        time_in_force,
        false,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();

    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = tc
                .rx
                .recv()
                .await
                .expect("execution event channel closed before no-liquidity rejection");

            if let ExecutionEvent::Order(event) = event
                && event.client_order_id() == client_order_id
            {
                let rejected = matches!(event, OrderEventAny::Rejected(_));
                events.push(event);

                if rejected {
                    break;
                }
            }
        }
    })
    .await
    .expect("no-liquidity rejection");

    tc.client.disconnect().await.unwrap();
    while let Ok(event) = tc.rx.try_recv() {
        if let ExecutionEvent::Order(event) = event
            && event.client_order_id() == client_order_id
        {
            events.push(event);
        }
    }

    for event in &events {
        order.apply(event.clone()).unwrap();
    }

    let requests = ws_state.submitted_orders.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["time_in_force"], wire_time_in_force);
    assert_eq!(requests[0]["limit_price"], "3000.00");
    assert_eq!(requests[0]["amount"], "0.123");
    assert_eq!(
        events
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        [OrderEventType::Submitted, OrderEventType::Rejected],
    );

    let OrderEventAny::Rejected(rejected) = &events[1] else {
        unreachable!();
    };

    assert_eq!(rejected.trader_id, order.trader_id());
    assert_eq!(rejected.strategy_id, order.strategy_id());
    assert_eq!(rejected.instrument_id, instrument_id);
    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(rejected.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(
        rejected.reason.as_str(),
        "11009: Zero liquidity for market or IOC/FOK order",
    );
    assert!(!rejected.due_post_only);
    assert!(!rejected.reconciliation);
    assert_eq!(order.status(), OrderStatus::Rejected);
    assert_eq!(order.filled_qty(), Quantity::from("0.000"));
    assert_eq!(order.venue_order_id(), None);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_post_only_cross_jsonrpc_sets_due_post_only() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {
            "code": 11008,
            "message": "Post only order cannot cross the market"
        }
    }));
    let mut tc = build_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-POST-ONLY-CROSS");
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
        TimeInForce::Gtc,
        true,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "OrderRejected post-only cross",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event {
        let reason = rejected.reason.as_str();
        assert!(rejected.due_post_only);
        assert!(
            reason.contains("11008") && reason.contains("Post only order cannot cross the market"),
            "unexpected reject reason: {reason}",
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::internal_error(-32603)]
#[case::order_confirmation_timeout(9000)]
#[case::engine_confirmation_timeout(9001)]
#[tokio::test]
async fn test_submit_order_jsonrpc_ambiguous_does_not_emit_order_rejected(#[case] code: i64) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {"code": code, "message": "Internal venue error"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-SUBMIT-RETRY");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    // OrderSubmitted lands synchronously; drain it so the timeout below
    // only watches for a stray Rejected emission.
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Rejected(_))) => {
                    return Some("unexpected OrderRejected on retryable code");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "ambiguous JSON-RPC code must not emit OrderRejected, was {outcome:?}",
    );

    assert_eq!(ws_state.submitted_orders.lock().await.len(), 1);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_rate_limit_jsonrpc_emits_order_rejected() {
    // Observed venue behavior: Derive returns `-32000 Rate limit exceeded`
    // for throttled requests. The code sits in the JSON-RPC server-error
    // range and is HTTP-retryable, but the matching engine never saw the
    // request: the gateway threw it out. This is a *definitive* rejection
    // for the write outcome, so the adapter must emit OrderRejected to
    // clear the engine's PendingSubmit. The narrower ambiguous classifier
    // `is_write_outcome_ambiguous_jsonrpc` exists so codes like this are
    // not silently swallowed.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {"code": -32000, "message": "Rate limit exceeded: 0xwallet-nonMatching"}
    }));
    let mut tc = build_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-RATE-LIMIT");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "OrderRejected event for rate limit",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event {
        let reason = rejected.reason.as_str();
        assert!(!rejected.due_post_only);
        assert!(
            reason.contains("-32000") && reason.contains("Rate limit"),
            "unexpected reject reason: {reason}",
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(OrderType::Limit, false, None, "UNSUPPORTED_TIME_IN_FORCE: DAY")]
#[case(OrderType::Limit, true, None, "UNSUPPORTED_QUOTE_QUANTITY")]
#[case(OrderType::Market, true, None, "UNSUPPORTED_QUOTE_QUANTITY")]
#[case(OrderType::StopMarket, true, None, "UNSUPPORTED_QUOTE_QUANTITY")]
#[case(OrderType::StopLimit, true, None, "UNSUPPORTED_QUOTE_QUANTITY")]
#[case(OrderType::MarketIfTouched, true, None, "UNSUPPORTED_QUOTE_QUANTITY")]
#[case(OrderType::LimitIfTouched, true, None, "UNSUPPORTED_QUOTE_QUANTITY")]
#[case(
    OrderType::Limit,
    false,
    Some("0.137"),
    "VALIDATION_FAILED: Derive does not support display_qty iceberg instructions"
)]
#[case(
    OrderType::StopMarket,
    false,
    Some("0.137"),
    "VALIDATION_FAILED: Derive does not support display_qty iceberg instructions"
)]
#[case(
    OrderType::StopLimit,
    false,
    Some("0.137"),
    "VALIDATION_FAILED: Derive does not support display_qty iceberg instructions"
)]
#[case(
    OrderType::LimitIfTouched,
    false,
    Some("0.137"),
    "VALIDATION_FAILED: Derive does not support display_qty iceberg instructions"
)]
#[tokio::test]
async fn test_submit_order_list_denies_every_leg_before_submission(
    #[case] order_type: OrderType,
    #[case] quote_qty: bool,
    #[case] display_qty: Option<&str>,
    #[case] reason: &str,
    #[values(false, true)] invalid_first: bool,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    if order_type == OrderType::Market {
        let quote = QuoteTick::new(
            instrument_id,
            Price::from("3500.00"),
            Price::from("3501.00"),
            Quantity::from("1.000"),
            Quantity::from("2.000"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        tc.cache.borrow_mut().add_quote(quote).unwrap();
    }

    let valid = build_limit_order(
        instrument_id,
        ClientOrderId::from("LIST-VALID"),
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );

    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("LIST-INVALID"))
        .side(side)
        .quantity(Quantity::from("2.000"))
        .quote_quantity(quote_qty)
        .price(Price::from("3501.00"))
        .trigger_price(Price::from("3501.00"))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(if display_qty.is_some() {
            TimeInForce::Gtc
        } else if quote_qty {
            TimeInForce::Ioc
        } else {
            TimeInForce::Day
        });

    if let Some(qty) = display_qty {
        builder.display_qty(Quantity::from(qty));
    }

    let invalid = builder.build();

    let orders = if invalid_first {
        vec![invalid.clone(), valid.clone()]
    } else {
        vec![valid.clone(), invalid.clone()]
    };

    for order in &orders {
        add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    }

    let list_id = OrderListId::from("DENIED-LIST");

    let order_list = OrderList::new(
        list_id,
        instrument_id,
        StrategyId::from("S-1"),
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        order_list,
        orders.iter().map(OrderInitialized::from).collect(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    tc.client.submit_order_list(cmd).unwrap();
    let mut denied = Vec::new();
    let mut submitted = Vec::new();

    while let Ok(event) = tc.rx.try_recv() {
        match event {
            ExecutionEvent::Order(OrderEventAny::Denied(event)) => {
                denied.push((event.client_order_id, event.reason));
            }
            ExecutionEvent::Order(OrderEventAny::Submitted(event)) => {
                submitted.push(event.client_order_id);
            }
            _ => {}
        }
    }

    tc.client.disconnect().await.unwrap();
    denied.sort_by_key(|entry| entry.0);

    assert_eq!(submitted, Vec::<ClientOrderId>::new());
    assert_eq!(
        denied,
        vec![
            (invalid.client_order_id(), Ustr::from(reason)),
            (
                valid.client_order_id(),
                Ustr::from("ORDER_LIST_DENIED: DENIED-LIST")
            ),
        ]
    );
    assert_eq!(rest_state.order_writes.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_trigger_orders.lock().await.len(), 0);
    assert_eq!(ws_state.replace_orders.lock().await.len(), 0);
}

#[rstest]
#[case::oto(Some(ContingencyType::Oto), false)]
#[case::oco(Some(ContingencyType::Oco), false)]
#[case::ouo(Some(ContingencyType::Ouo), false)]
#[case::parent_only(None, true)]
#[case::linked_only(None, false)]
#[tokio::test]
async fn test_submit_order_list_denies_native_linkage_before_submission(
    #[case] contingency_type: Option<ContingencyType>,
    #[case] parent_only: bool,
    #[values(false, true)] independent_first: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let list_id = OrderListId::from("CONTINGENT-LIST");
    let first_id = ClientOrderId::from("LIST-FIRST");
    let second_id = ClientOrderId::from("LIST-SECOND");
    let mut orders = Vec::new();

    for (id, linked_id, side, price, qty) in [
        (first_id, second_id, OrderSide::Buy, "3500.00", "1.000"),
        (second_id, first_id, OrderSide::Sell, "3600.00", "2.000"),
    ] {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("S-1"))
            .instrument_id(instrument_id)
            .client_order_id(id)
            .side(side)
            .quantity(Quantity::from(qty))
            .price(Price::from(price))
            .time_in_force(TimeInForce::Gtc)
            .order_list_id(list_id);

        if id == second_id && (contingency_type == Some(ContingencyType::Oto) || parent_only) {
            builder.parent_order_id(first_id);
        } else if let Some(contingency_type) = contingency_type {
            builder
                .contingency_type(contingency_type)
                .linked_order_ids(vec![linked_id]);
        } else if id == second_id {
            builder.linked_order_ids(vec![first_id]);
        }

        orders.push(builder.build());
    }

    let independent = build_limit_order(
        instrument_id,
        ClientOrderId::from("LIST-INDEPENDENT"),
        OrderSide::Buy,
        Price::from("3400.00"),
        Quantity::from("3.000"),
    );
    orders.insert(if independent_first { 0 } else { 2 }, independent);
    for order in &orders {
        add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    }

    let order_list = OrderList::new(
        list_id,
        instrument_id,
        StrategyId::from("S-1"),
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        order_list,
        orders.iter().map(OrderInitialized::from).collect(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    tc.client.submit_order_list(cmd).unwrap();
    let mut events = Vec::new();

    while let Ok(event) = tc.rx.try_recv() {
        if let ExecutionEvent::Order(event) = event {
            events.push(event);
        }
    }

    tc.client.disconnect().await.unwrap();

    assert_eq!(events.len(), orders.len());

    for (event, order) in events.iter().zip(&orders) {
        let OrderEventAny::Denied(event) = event else {
            panic!("Expected OrderDenied, found {event:?}");
        };

        assert_eq!(event.trader_id, order.trader_id());
        assert_eq!(event.strategy_id, order.strategy_id());
        assert_eq!(event.instrument_id, order.instrument_id());
        assert_eq!(event.client_order_id, order.client_order_id());
        assert_eq!(
            event.reason,
            Ustr::from(
                "UNSUPPORTED_ORDER_LIST: Derive does not support native contingent order lists"
            )
        );
    }

    assert_eq!(rest_state.order_writes.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_trigger_orders.lock().await.len(), 0);
    assert_eq!(ws_state.replace_orders.lock().await.len(), 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_delegates_per_order(#[values(false, true)] empty_links: bool) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("STRAT-LIST-A"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3500.00"))
        .time_in_force(TimeInForce::Gtc);

    if empty_links {
        builder.linked_order_ids(vec![]);
    }

    let mut order_a = builder.build();
    let mut order_b = build_limit_order(
        instrument_id,
        ClientOrderId::from("STRAT-LIST-B"),
        OrderSide::Sell,
        Price::from("3501.00"),
        Quantity::from("1.000"),
    );
    let list_id = OrderListId::from("OL-1");
    order_a.set_order_list_id(list_id);
    order_b.set_order_list_id(list_id);
    tc.cache
        .borrow_mut()
        .add_order(order_a.clone(), None, None, false)
        .expect("insert A");
    tc.cache
        .borrow_mut()
        .add_order(order_b.clone(), None, None, false)
        .expect("insert B");

    let order_list = OrderList::new(
        list_id,
        instrument_id,
        StrategyId::from("S-1"),
        vec![order_a.client_order_id(), order_b.client_order_id()],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        order_list,
        vec![
            OrderInitialized::from(&order_a),
            OrderInitialized::from(&order_b),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    tc.client
        .submit_order_list(cmd)
        .expect("submit_order_list Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { state.submitted_orders.lock().await.len() >= 2 }
        },
        "two submit posts",
    )
    .await;

    let posts = ws_state.submitted_orders.lock().await;
    let mut labels: Vec<&str> = posts
        .iter()
        .map(|b| b["label"].as_str().unwrap_or(""))
        .collect();
    labels.sort_unstable();
    assert_eq!(labels, vec!["STRAT-LIST-A", "STRAT-LIST-B"]);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::cancel_stale(0)]
#[case::cancel_missing(1)]
#[case::modify_stale(2)]
#[case::cancel_all_stale(3)]
#[case::modify_quantity_only(4)]
#[case::modify_price_only(5)]
#[case::cancel_during_replace(6)]
#[case::cancel_during_external_replace(7)]
#[tokio::test]
async fn test_commands_use_current_replacement_binding(#[case] operation: u8) {
    let ws_state = WsState::default();
    let rest_state = RestState::default();
    let cid = ClientOrderId::from("CURRENT-BINDING");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let old_id = VenueOrderId::from("current-old");
    let current_id = VenueOrderId::from("ord-replaced-1");
    let original = order_json_with(
        old_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    *ws_state.order_reply.lock().await = Some(json!({"result": {"order": original}}));
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let order = build_limit_order(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );

    if operation == 7 {
        let order = accepted_order(order, old_id, AccountId::from("DERIVE-001"));
        add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));
        rest_state
            .get_order_responses
            .lock()
            .await
            .insert(old_id.to_string(), original);
    } else {
        add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
        submit_and_apply_acceptance(&mut tc, &order).await;
    }

    let mut first_replacement = order_json_with(
        current_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    first_replacement["replaced_order_id"] = json!(old_id.as_str());
    *ws_state.replace_reply.lock().await = Some(json!({"result": {
        "order": first_replacement,
        "cancelled_order": order_json_with(old_id.as_str(), cid.as_str(), "buy", "ETH-PERP", 1_700_000_002_000, "cancelled"),
    }}));
    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            Some(old_id),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    if matches!(operation, 6 | 7) {
        tc.client
            .cancel_order(CancelOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                cid,
                Some(old_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    }

    let updated = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_))),
        "updated",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = updated else {
        unreachable!()
    };

    assert_eq!(updated.venue_order_id, Some(current_id));

    if matches!(operation, 2 | 4 | 5) {
        let mut replacement = order_json_with(
            "current-next",
            cid.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_003_000,
            "open",
        );
        replacement["replaced_order_id"] = json!(current_id.as_str());
        *ws_state.replace_reply.lock().await = Some(json!({"result": {"order": replacement,
            "cancelled_order": order_json_with(current_id.as_str(), cid.as_str(), "buy", "ETH-PERP", 1_700_000_003_000, "cancelled"),
        }}));
        tc.client
            .modify_order(ModifyOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                cid,
                Some(old_id),
                (operation != 5).then_some(Quantity::from("2.000")),
                (operation != 4).then_some(Price::from("3506.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else if operation == 3 {
        tc.client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                Some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else if !matches!(operation, 6 | 7) {
        tc.client
            .cancel_order(CancelOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                cid,
                (operation == 0).then_some(old_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    }

    wait_until(
        || {
            let state = ws_state.clone();

            async move {
                if matches!(operation, 2 | 4 | 5) {
                    state.replace_orders.lock().await.len() == 2
                } else {
                    state.cancelled_orders.lock().await.len()
                        + state.cancelled_labels.lock().await.len()
                        == 1
                }
            }
        },
        "next command posted",
    )
    .await;

    let requested_id = if matches!(operation, 2 | 4 | 5) {
        ws_state.replace_orders.lock().await[1]["order_id_to_cancel"].clone()
    } else {
        ws_state
            .cancelled_orders
            .lock()
            .await
            .first()
            .map_or(Value::Null, |request| request["order_id"].clone())
    };

    let expected_price = if operation == 4 { "3505.00" } else { "3506.00" };

    if matches!(operation, 2 | 4 | 5) {
        let writes = ws_state.replace_orders.lock().await;
        assert_eq!(writes[1]["amount"], json!("2.000"));
        assert_eq!(writes[1]["limit_price"], json!(expected_price));
    }

    tc.client.disconnect().await.unwrap();

    assert_eq!(requested_id, json!(current_id.as_str()));
    assert!(ws_state.cancelled_labels.lock().await.is_empty());
}

async fn submit_and_apply_acceptance(tc: &mut TestClient, order: &OrderAny) {
    tc.client.submit_order(submit_cmd(order)).unwrap();
    let accepted = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "accepted",
    )
    .await;

    let ExecutionEvent::Order(accepted) = accepted else {
        unreachable!()
    };

    tc.cache.borrow_mut().update_order(&accepted).unwrap();
}

#[rstest]
#[case::working("open", None, false)]
#[case::terminal("cancelled", None, false)]
#[case::terminal_before_cancel("cancelled", None, true)]
#[case::filled_before_cancel("filled", None, true)]
#[case::unrelated_notification("open", Some("orders"), false)]
#[case::unrelated_fill("open", Some("trades"), false)]
#[tokio::test]
async fn test_cancel_during_submit_targets_confirmed_order(
    #[case] order_status: &str,
    #[case] unrelated_channel: Option<&str>,
    #[case] terminal_before_cancel: bool,
) {
    let ws_state = WsState::default();
    let order = build_limit_order(
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("PENDING-SUBMIT"),
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    let venue_order_id = "confirmed-submit";
    *ws_state.order_reply.lock().await = Some(json!({"result": {"order": order_json_with(
        venue_order_id, order.client_order_id().as_str(), "buy", "ETH-PERP", 1_700_000_001_000, order_status,
    )}}));

    if let Some(channel) = unrelated_channel {
        let foreign = if channel == "orders" {
            let mut row = order_json_with(
                "foreign-order",
                order.client_order_id().as_str(),
                "buy",
                "ETH-PERP",
                1_700_000_001_000,
                "open",
            );
            row["nonce"] = json!("42");
            row
        } else {
            trade_json_with_label(
                "unrelated-trade",
                "foreign-order",
                "ETH-PERP",
                order.client_order_id().as_str(),
            )
        };

        *ws_state.order_notification_before_reply.lock().await = Some(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.{channel}"),
            &json!([foreign]),
        ));
    }

    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));

    let cancel = || {
        CancelOrder::new(
            order.trader_id(),
            Some(ClientId::from("DERIVE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    };

    tc.client.submit_order(submit_cmd(&order)).unwrap();
    if !terminal_before_cancel {
        tc.client.cancel_order(cancel()).unwrap();
    }

    if order_status == "open" {
        wait_until(
            || async {
                !ws_state.cancelled_orders.lock().await.is_empty()
                    || !ws_state.cancelled_labels.lock().await.is_empty()
            },
            "cancel posted",
        )
        .await;
    } else {
        drain_until(
            &mut tc.rx,
            |evt| match evt {
                ExecutionEvent::Order(OrderEventAny::Accepted(_)) => order_status == "filled",
                ExecutionEvent::Order(OrderEventAny::Canceled(_)) => order_status == "cancelled",
                _ => false,
            },
            "terminal submit",
        )
        .await;

        if terminal_before_cancel {
            tc.client.cancel_order(cancel()).unwrap();
        }
    }

    tc.client.disconnect().await.unwrap();

    let posts = ws_state.cancelled_orders.lock().await;

    if order_status == "open" {
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["order_id"], json!(venue_order_id));
        assert_eq!(posts[0]["subaccount_id"], json!(TEST_SUBACCOUNT));
        assert_eq!(posts[0]["instrument_name"], json!("ETH-PERP"));
    } else {
        assert!(posts.is_empty());
    }

    assert!(ws_state.cancelled_labels.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_individual_cancel_fences_later_replacement() {
    let ws = WsState::default();
    let mut tc = build_client(RestState::default(), ws.clone()).await;
    tc.client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("CANCEL-FENCES-REPLACE");
    let venue_order_id = VenueOrderId::from("cancel-original");
    let order = accepted_order(
        build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        venue_order_id,
        AccountId::from("DERIVE-001"),
    );
    let trader_id = order.trader_id();
    let strategy_id = order.strategy_id();
    let client_id = Some(ClientId::from("DERIVE"));
    add_order_to_cache(&tc.cache, order, client_id);

    tc.client
        .cancel_order(CancelOrder::new(
            trader_id,
            client_id,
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
    let modify_id = UUID4::new();
    tc.client
        .modify_order(ModifyOrder::new(
            trader_id,
            client_id,
            strategy_id,
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("2.000")),
            None,
            None,
            modify_id,
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_))),
        "modify denied while cancel owns admission",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denial)) = event else {
        unreachable!()
    };

    assert_eq!(denial.causation_id, Some(modify_id));
    assert_eq!(denial.reason, "Another Derive order command is pending");
    wait_until(
        || async { !ws.cancelled_orders.lock().await.is_empty() },
        "cancel posted",
    )
    .await;
    tc.client.disconnect().await.unwrap();
    assert_eq!(
        ws.cancelled_orders.lock().await[0]["order_id"],
        json!(venue_order_id.as_str())
    );
    assert!(ws.replace_orders.lock().await.is_empty());
}

#[rstest]
#[case::no_evidence(false)]
#[case::rest_proves_submit(true)]
#[tokio::test]
async fn test_deferred_cancel_expires_without_proven_submit_binding(#[case] prove_by_rest: bool) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {"code": 9000, "message": "Order confirmation timeout"}
    }));
    let order = build_limit_order(
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("AMBIGUOUS-SUBMIT"),
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );

    let mut tc = build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut cfg| {
        cfg.ws_timeout_secs = Some(1);
        cfg
    })
    .await;

    tc.client.connect().await.unwrap();
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    tc.client.submit_order(submit_cmd(&order)).unwrap();

    for reason in [
        "Derive deferred cancel expired before transmission",
        "Derive cancel could not prove the current venue order",
    ] {
        let command_id = UUID4::new();
        tc.client
            .cancel_order(CancelOrder::new(
                order.trader_id(),
                Some(ClientId::from("DERIVE")),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                None,
                command_id,
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        let event = drain_until(
            &mut tc.rx,
            |evt| matches!(evt, ExecutionEvent::Order(OrderEventAny::CancelDenied(_))),
            "deferred cancel denied before transmission",
        )
        .await;

        let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = event else {
            unreachable!();
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.causation_id, Some(command_id));
        assert_eq!(denied.venue_order_id, None);
        assert_eq!(denied.reason, reason);
    }

    assert_eq!(ws_state.submitted_orders.lock().await.len(), 1);
    assert!(ws_state.cancelled_orders.lock().await.is_empty());
    assert!(ws_state.cancelled_labels.lock().await.is_empty());

    if prove_by_rest {
        prove_submit_and_cancel(&tc, &rest_state, &ws_state, &order).await;
    }

    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::paced("S-1", 6)]
#[case::unclaimed_external("EXTERNAL", 1)]
#[tokio::test]
async fn test_individual_cancel_preserves_pacing_and_venue_rejections(
    #[case] owner: &str,
    #[case] count: usize,
) {
    let ws = WsState::default();
    *ws.cancel_reply.lock().await =
        Some(json!({"error": {"code": 11006, "message": "Order does not exist"}}));

    let mut tc =
        build_report_client_with_config(RestState::default(), ws.clone(), None, |mut cfg| {
            cfg.ws_timeout_secs = Some(1);
            cfg.max_matching_requests_per_second = Some(1);
            cfg
        })
        .await;

    let strategy = StrategyId::from("S-1");
    let instrument = InstrumentId::from("ETH-PERP.DERIVE");
    let mut expected = HashMap::new();

    for index in 0..count {
        let cid = ClientOrderId::new(format!("PACED-CANCEL-{index}"));
        let venue_id = VenueOrderId::new(format!("paced-native-{index}"));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from(owner))
            .instrument_id(instrument)
            .client_order_id(cid)
            .side(OrderSide::Buy)
            .price(Price::from("3500.00"))
            .quantity(Quantity::from("1.000"))
            .build();
        add_order_to_cache(
            &tc.cache,
            accepted_order(order, venue_id, AccountId::from("DERIVE-001")),
            Some(ClientId::from("DERIVE")),
        );
        expected.insert(cid, venue_id);
    }

    tc.client.connect().await.unwrap();
    for (&cid, &venue_id) in &expected {
        tc.client
            .cancel_order(CancelOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                strategy,
                instrument,
                cid,
                Some(venue_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    }

    let rejected = tokio::time::timeout(Duration::from_secs(9), async {
        let mut rejected = HashMap::new();
        while rejected.len() < count {
            match tc.rx.recv().await.unwrap() {
                ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
                    assert_eq!(event.strategy_id, strategy);
                    assert_eq!(event.reason, "11006: Order does not exist");
                    assert!(
                        rejected
                            .insert(event.client_order_id, event.venue_order_id.unwrap())
                            .is_none()
                    );
                }
                ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => {
                    panic!(
                        "cancel must reach venue instead of being denied: {:?}",
                        event.reason
                    );
                }
                _ => {}
            }
        }

        rejected
    })
    .await
    .expect("venue returned rejections for every cancel");

    tc.client.disconnect().await.unwrap();

    assert_eq!(rejected, expected);
    assert_eq!(ws.cancelled_orders.lock().await.len(), count);
    assert!(ws.cancelled_labels.lock().await.is_empty());
}

#[tokio::test]
async fn test_private_fill_replay_retries_submit_verification() {
    let rest = RestState::default();
    *rest.get_order_response.lock().await = json!({
        "id": 1, "error": {"code": 11006, "message": "Does not exist", "data": null},
    });
    let ws = WsState::default();
    *ws.order_reply.lock().await = Some(json!({
        "error": {"code": 9000, "message": "Order confirmation timeout"},
    }));
    let cid = ClientOrderId::from("REPLAYED-SUBMIT-FILL");
    let order = build_limit_order(
        InstrumentId::from("ETH-PERP.DERIVE"),
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    let mut tc = build_report_client(rest.clone(), ws.clone()).await;
    tc.client.connect().await.unwrap();
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let mut native = order_json_with(
        "replay-native",
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "filled",
    );
    native["filled_amount"] = json!("1");
    let mut rows = json!([native]);
    correlate_with_submit(&ws, &mut rows).await;
    let frame = make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([trade_json_with_label(
            "replay-trade",
            "replay-native",
            "ETH-PERP",
            cid.as_str(),
        )]),
    );
    ws.push_notification(frame.clone());
    wait_until(
        || async { !rest.order_history_calls.lock().await.is_empty() },
        "first fill lookup must fall back after REST has no order",
    )
    .await;
    *rest.get_order_response.lock().await = rows[0].take();
    ws.push_notification(frame);

    let accepted = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "nonce-verified acceptance after trade replay",
    )
    .await;
    let filled = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "one fill after trade replay",
    )
    .await;
    tc.client.disconnect().await.unwrap();

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted else {
        unreachable!()
    };

    let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled else {
        unreachable!()
    };

    assert_eq!(accepted.client_order_id, cid);
    assert_eq!(accepted.venue_order_id, VenueOrderId::from("replay-native"));
    assert_eq!(filled.client_order_id, cid);
    assert_eq!(filled.venue_order_id, accepted.venue_order_id);
    assert_eq!(filled.trade_id, TradeId::from("replay-trade"));
    assert_eq!(filled.last_qty, Quantity::from("1.000"));
    assert_eq!(rest.get_order_calls.lock().await.len(), 2);
    assert!(!std::iter::from_fn(|| tc.rx.try_recv().ok()).any(|event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Filled(_))
        )
    }));
}

#[rstest]
#[case::order_history(true, false, false, "filled", "1", false, None)]
#[case::history_reused_label(true, true, false, "filled", "1", false, None)]
#[case::order_lookup(false, false, false, "filled", "1", false, None)]
#[case::single_order_probe(false, false, true, "filled", "1", false, None)]
#[case::partially_filled_cancel(false, false, false, "cancelled", "0.4", false, None)]
#[case::history_stale_open(true, false, false, "filled", "1", true, None)]
#[case::history_linked_replacement(true, true, false, "cancelled", "0.4", false, None)]
#[case::order_probe_then_mass(true, true, false, "cancelled", "0.4", false, Some(false))]
#[case::order_probe_then_fills(true, true, false, "cancelled", "0.4", false, Some(true))]
#[tokio::test]
async fn test_reconnect_recovers_submit_from_rest_fill(
    #[case] in_history: bool,
    #[case] reused_label: bool,
    #[case] probe_first: bool,
    #[case] native_status: &str,
    #[case] fill_qty: &str,
    #[case] stale_snapshot: bool,
    #[case] order_only_then_fills: Option<bool>,
) {
    let rest = RestState::default();
    *rest.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    let ws = WsState::default();
    *ws.order_reply.lock().await = Some(json!({
        "error": {"code": 9000, "message": "Order confirmation timeout"}
    }));
    let registry = SocketReconnectRegistry::default();
    let cid = ClientOrderId::from("REST-FILLED-SUBMIT");
    let venue_id = VenueOrderId::from("rest-filled-native");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let order = build_limit_order(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    let mut tc =
        build_report_client_with_config(rest.clone(), ws.clone(), Some(&registry), |cfg| cfg).await;
    tc.client.connect().await.unwrap();
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    tc.client.submit_order(submit_cmd(&order)).unwrap();

    let now_ms = get_atomic_clock_realtime().get_time_ms();
    let mut row = order_json_with(
        venue_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        now_ms as i64,
        native_status,
    );
    row["creation_timestamp"] = json!(now_ms);
    row["filled_amount"] = json!(fill_qty);
    row["average_price"] = json!("3505");
    let mut rows = json!([row]);
    correlate_with_submit(&ws, &mut rows).await;
    let mut row = rows[0].take();
    let nonce = row["nonce"].clone();
    row["nonce"] = json!("0");
    assert_ne!(row["nonce"], nonce);
    *rest.get_order_response.lock().await = row.clone();

    let mut trade = trade_json_with_label(
        "rest-filled-trade",
        venue_id.as_str(),
        "ETH-PERP",
        cid.as_str(),
    );
    trade["timestamp"] = json!(now_ms);
    let linked_replacement = reused_label && native_status == "cancelled";
    trade["trade_amount"] = json!(if linked_replacement { "0.1" } else { fill_qty });
    let mut trades = vec![trade];
    if linked_replacement {
        let mut second = trades[0].clone();
        second["trade_id"] = json!("rest-filled-trade-2");
        second["trade_amount"] = json!("0.3");
        second["timestamp"] = json!(now_ms + 1);
        trades.insert(0, second);
        let mut successor = trade_json_with_label(
            "rest-successor-trade",
            "rest-reused-label",
            "ETH-PERP",
            cid.as_str(),
        );
        successor["trade_amount"] = json!("0.1");
        successor["timestamp"] = json!(now_ms + 2);
        let mut later_successor = successor.clone();
        later_successor["trade_id"] = json!("rest-successor-trade-2");
        later_successor["timestamp"] = json!(now_ms + 3);
        trades.insert(0, successor);
        trades.insert(0, later_successor);
    }

    *rest.trade_history_response.lock().await = json!({
        "trades": trades, "pagination": {"count": trades.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });

    let error = tc.client.generate_mass_status(None).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for REST-FILLED-SUBMIT"
    );
    assert!(
        !std::iter::from_fn(|| tc.rx.try_recv().ok())
            .any(|event| { matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))) })
    );

    row["nonce"] = nonce;
    let partial_cancel = native_status == "cancelled";
    if in_history {
        set_submit_recovery_history(&rest, row, reused_label, partial_cancel, stale_snapshot).await;
    } else {
        *rest.get_order_response.lock().await = row;
    }

    if linked_replacement {
        let lookups = rest.get_order_calls.lock().await.len();
        if order_only_then_fills.is_some() {
            probe_linked_parent_order(&mut tc, &rest).await;
        }

        assert_recovered_parent_fills(&mut tc, &rest, &ws, cid, venue_id, order_only_then_fills)
            .await;
        assert_eq!(
            rest.get_order_calls.lock().await[lookups..]
                .iter()
                .filter(|call| call["order_id"] == "rest-reused-label")
                .count(),
            1,
        );
        tc.client.disconnect().await.unwrap();
        return;
    }

    if probe_first {
        let cmd = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(cid),
            Some(venue_id),
            None,
            None,
            None,
        );

        assert!(tc.client.generate_order_status_report_task(&cmd).is_none());
        let report = tc
            .client
            .generate_order_status_report(&cmd)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, venue_id);
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert!(tc.client.generate_order_status_report_task(&cmd).is_some());
    }

    request_execution_reconnect(&registry);
    let mut accepted = Vec::new();
    let mut canceled = Vec::new();

    let mass = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match tc.rx.recv().await.unwrap() {
                ExecutionEvent::Order(OrderEventAny::Accepted(event)) => accepted.push(event),
                ExecutionEvent::Order(OrderEventAny::Canceled(event)) => canceled.push(event),
                ExecutionEvent::Report(ExecutionReport::MassStatus(mass)) => break mass,
                _ => {}
            }
        }
    })
    .await
    .expect("REST-only reconnect publishes mass status");

    tc.client.disconnect().await.unwrap();

    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].client_order_id, cid);
    assert_eq!(accepted[0].venue_order_id, venue_id);
    assert_eq!(accepted[0].ts_event, UnixNanos::from(now_ms * 1_000_000));
    assert!(mass.reports_complete());
    let orders = mass.order_reports();
    let fills = mass.fill_reports();
    assert_eq!(orders.len(), if reused_label { 2 } else { 1 });

    if reused_label {
        assert_eq!(
            orders[&VenueOrderId::from("rest-reused-label")].client_order_id,
            None
        );
    }

    assert_eq!(canceled.len(), usize::from(partial_cancel));

    if let Some(canceled) = canceled.first() {
        assert_eq!(canceled.client_order_id, cid);
        assert_eq!(canceled.venue_order_id, Some(venue_id));
    }

    assert_eq!(orders[&venue_id].client_order_id, Some(cid));
    assert_eq!(
        orders[&venue_id].order_status,
        if partial_cancel {
            OrderStatus::Canceled
        } else if stale_snapshot {
            OrderStatus::Accepted
        } else {
            OrderStatus::Filled
        },
    );
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&venue_id].len(), 1);
    assert_eq!(fills[&venue_id][0].client_order_id, Some(cid));
    assert_eq!(fills[&venue_id][0].last_qty, Quantity::from(fill_qty));

    if stale_snapshot {
        assert_eq!(rest.get_order_calls.lock().await.len(), 2);
    }

    assert_eq!(
        fills[&venue_id][0].trade_id,
        TradeId::from("rest-filled-trade")
    );
}

async fn probe_linked_parent_order(tc: &mut TestClient, rest: &RestState) {
    let parent = rest.order_history_response.lock().await["orders"][0].clone();
    *rest.get_order_response.lock().await = parent;

    let cmd = GenerateOrderStatusReports::new(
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

    let result = tc.client.generate_order_status_reports(&cmd).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "unresolved Derive venue binding for REST-FILLED-SUBMIT",
    );
    assert!(!std::iter::from_fn(|| tc.rx.try_recv().ok()).any(|event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Canceled(_))
        )
    }));
}

async fn assert_recovered_parent_fills(
    tc: &mut TestClient,
    rest: &RestState,
    ws: &WsState,
    cid: ClientOrderId,
    venue_id: VenueOrderId,
    order_only_then_fills: Option<bool>,
) {
    let error = if order_only_then_fills == Some(true) {
        replay_parent_fills_across_reads(tc, rest, ws, venue_id).await
    } else {
        tc.client.generate_mass_status(None).await.unwrap_err()
    };

    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for REST-FILLED-SUBMIT",
    );
    let mut external = Vec::new();

    let events: Vec<_> = std::iter::from_fn(|| tc.rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                external.push(fill);
                None
            }
            ExecutionEvent::Report(ExecutionReport::Order(order)) => {
                panic!("tracked successor status must stay deferred: {order:?}");
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        external.len(),
        usize::from(order_only_then_fills == Some(true))
    );

    if let Some(fill) = external.first() {
        assert_eq!(fill.client_order_id, None);
        assert_eq!(
            fill.venue_order_id,
            VenueOrderId::from("rest-unrelated-order")
        );
        assert_eq!(fill.trade_id, TradeId::from("rest-unrelated-trade"));
    }

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(first),
        OrderEventAny::Filled(second),
    ] = events.as_slice()
    else {
        panic!("expected only the accepted parent and its fills: {events:?}");
    };

    assert_eq!(accepted.client_order_id, cid);
    assert_eq!(accepted.venue_order_id, venue_id);

    for (filled, trade_id, qty) in [
        (first, "rest-filled-trade", "0.1"),
        (second, "rest-filled-trade-2", "0.3"),
    ] {
        assert_eq!(filled.client_order_id, cid);
        assert_eq!(filled.venue_order_id, venue_id);
        assert_eq!(filled.trade_id, TradeId::from(trade_id));
        assert_eq!(filled.last_qty, Quantity::from(qty));
    }
}

async fn replay_parent_fills_across_reads(
    tc: &TestClient,
    rest: &RestState,
    ws: &WsState,
    venue_id: VenueOrderId,
) -> anyhow::Error {
    let full = rest.trade_history_response.lock().await.clone();
    let successor = full["trades"][0].clone();
    let label = successor["label"].as_str().unwrap();
    let unrelated = trade_json_with_label(
        "rest-unrelated-trade",
        "rest-unrelated-order",
        "ETH-PERP",
        label,
    );
    let parent = full["trades"].as_array().unwrap().last().unwrap().clone();
    *rest.trade_history_response.lock().await = json!({
        "trades": [parent], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut open = rest.open_orders_response.lock().await;
    let successor_order = open["orders"][0].clone();
    *open = json!({ "error": {"code": -32602, "message": "Open orders unavailable"} });
    drop(open);
    let lookups = rest.get_order_calls.lock().await.len();
    ws.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([successor_order]),
    ));
    ws.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([successor, unrelated]),
    ));
    wait_until(
        || async { rest.get_order_calls.lock().await.len() == lookups + 2 },
        "both unmatched fills are buffered and awaiting proof",
    )
    .await;

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(venue_id),
        None,
        None,
        None,
        None,
        None,
    );

    assert_eq!(
        tc.client
            .generate_fill_reports(cmd.clone())
            .await
            .unwrap_err()
            .to_string(),
        "unresolved Derive venue binding for REST-FILLED-SUBMIT",
    );
    *rest.trade_history_response.lock().await = full;
    tc.client.generate_fill_reports(cmd).await.unwrap_err()
}

#[tokio::test]
async fn test_rest_recovers_zero_fill_cancel_after_lost_submit_ack() {
    let (mut tc, rest, _, row) = submit_without_ack("cancelled").await;
    let cid = ClientOrderId::from("REST-UNACKED-SUBMIT");
    let venue_id = VenueOrderId::from("rest-unacked-native");
    *rest.order_history_response.lock().await = json!({
        "orders": [row], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });

    for _ in 0..2 {
        let status = tc.client.generate_mass_status(None).await.unwrap().unwrap();
        assert!(status.reports_complete());
        let orders = status.order_reports();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[&venue_id].client_order_id, Some(cid));
        assert_eq!(orders[&venue_id].order_status, OrderStatus::Canceled);
        assert_eq!(orders[&venue_id].filled_qty, Quantity::from("0.000"));
        assert!(status.fill_reports().is_empty());
    }

    let events: Vec<_> = std::iter::from_fn(|| tc.rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();

    let [
        OrderEventAny::Submitted(submitted),
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("expected submit, acceptance, and cancellation: {events:?}");
    };

    assert_eq!(submitted.client_order_id, cid);
    assert_eq!(accepted.client_order_id, cid);
    assert_eq!(accepted.venue_order_id, venue_id);
    assert_eq!(canceled.client_order_id, cid);
    assert_eq!(canceled.venue_order_id, Some(venue_id));
    tc.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_single_order_probe_keeps_parent_with_closed_successor_unresolved() {
    let (mut tc, rest, _, parent) = submit_without_ack("cancelled").await;
    let cid = ClientOrderId::from("REST-UNACKED-SUBMIT");
    let venue_id = VenueOrderId::from("rest-unacked-native");
    let mut successor = parent.clone();
    successor["order_id"] = json!("rest-closed-successor");
    successor["replaced_order_id"] = json!(venue_id.as_str());
    successor["nonce"] = json!("0");
    *rest.get_order_response.lock().await = parent;
    *rest.order_history_response.lock().await = json!({
        "orders": [successor], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(cid),
        Some(venue_id),
        None,
        None,
        None,
    );

    let error = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for REST-UNACKED-SUBMIT",
    );
    assert!(!std::iter::from_fn(|| tc.rx.try_recv().ok()).any(|event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Canceled(_))
        )
    }));
    tc.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_open_successor_proof_allows_parent_fill_without_order_history() {
    let (mut tc, rest, _, mut parent) = submit_without_ack("cancelled").await;
    let cid = ClientOrderId::from("REST-UNACKED-SUBMIT");
    let venue_id = VenueOrderId::from("rest-unacked-native");
    parent["filled_amount"] = json!("0.4");
    let mut successor = parent.clone();
    successor["order_id"] = json!("rest-open-successor");
    successor["replaced_order_id"] = json!(venue_id.as_str());
    successor["order_status"] = json!("open");
    successor["nonce"] = json!("0");
    *rest.get_order_response.lock().await = parent;
    *rest.open_orders_response.lock().await =
        json!({"orders": [successor], "subaccount_id": TEST_SUBACCOUNT});
    *rest.order_history_response.lock().await =
        json!({"error": {"code": -32602, "message": "Order history unavailable"}});
    let mut trade = trade_json_with_label(
        "rest-parent-trade",
        venue_id.as_str(),
        "ETH-PERP",
        cid.as_str(),
    );
    trade["trade_amount"] = json!("0.4");
    *rest.trade_history_response.lock().await = json!({
        "trades": [trade], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(venue_id),
        None,
        None,
        None,
        None,
        None,
    );

    let error = tc.client.generate_fill_reports(cmd).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for REST-UNACKED-SUBMIT",
    );

    let events: Vec<_> = std::iter::from_fn(|| tc.rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();

    let [
        OrderEventAny::Submitted(_),
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(filled),
    ] = events.as_slice()
    else {
        panic!("expected parent acceptance and fill with history unavailable: {events:?}");
    };

    assert_eq!(accepted.client_order_id, cid);
    assert_eq!(accepted.venue_order_id, venue_id);
    assert_eq!(filled.client_order_id, cid);
    assert_eq!(filled.venue_order_id, venue_id);
    assert_eq!(filled.trade_id, TradeId::from("rest-parent-trade"));
    assert_eq!(filled.last_qty, Quantity::from("0.4"));
    assert!(rest.order_history_calls.lock().await.is_empty());
    tc.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_superseded_reconnect_does_not_confirm_rest_submit() {
    let (mut tc, rest, (ws, registry), row) = submit_without_ack("open").await;
    let cid = ClientOrderId::from("REST-UNACKED-SUBMIT");
    let venue_id = VenueOrderId::from("rest-unacked-native");

    while tc.rx.try_recv().is_ok() {}
    let mut response = rest.open_orders_response.lock().await;
    *response = json!({"orders": [row], "subaccount_id": TEST_SUBACCOUNT});
    let initial_reads = rest.open_orders_calls.lock().await.len();
    request_execution_reconnect(&registry);
    wait_until(
        || async { rest.open_orders_calls.lock().await.len() == initial_reads + 1 },
        "first reconnect is waiting on the open order snapshot",
    )
    .await;
    drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "first recovery account refresh",
    )
    .await;

    let replay = ws.subscribe_status.lock().await;
    request_execution_reconnect(&registry);
    wait_until(
        || async { ws.subscribe_frames.lock().await.len() == 3 },
        "second reconnect awaits subscription replay",
    )
    .await;
    drop(response);
    let premature = tokio::time::timeout(Duration::from_millis(200), tc.rx.recv()).await;
    drop(replay);
    assert!(
        premature.is_err(),
        "superseded recovery emitted {premature:?}"
    );

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "current recovery confirms the pending submit",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        unreachable!()
    };

    assert_eq!(accepted.client_order_id, cid);
    assert_eq!(accepted.venue_order_id, venue_id);
    drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::MassStatus(_))
            )
        },
        "current recovery publishes mass status",
    )
    .await;

    tc.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_superseded_private_fill_verification_waits_for_recovery() {
    let (mut tc, rest, (ws, registry), mut row) = submit_without_ack("filled").await;
    let cid = ClientOrderId::from("REST-UNACKED-SUBMIT");
    let venue_id = VenueOrderId::from("rest-unacked-native");
    row["filled_amount"] = json!("1");

    while tc.rx.try_recv().is_ok() {}
    let mut response = rest.get_order_response.lock().await;
    *response = row.clone();
    let frame = make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([trade_json_with_label(
            "superseded-verification-trade",
            venue_id.as_str(),
            "ETH-PERP",
            cid.as_str(),
        )]),
    );
    ws.push_notification(frame);
    wait_until(
        || async { rest.get_order_calls.lock().await.len() == 1 },
        "private fill verification waits on the signed order response",
    )
    .await;

    let replay = ws.subscribe_status.lock().await;
    request_execution_reconnect(&registry);
    wait_until(
        || async { ws.subscribe_frames.lock().await.len() == 2 },
        "replacement connection awaits subscription replay",
    )
    .await;
    drop(response);
    let premature = tokio::time::timeout(Duration::from_millis(200), tc.rx.recv()).await;
    *rest.order_history_response.lock().await = json!({
        "orders": [row], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    drop(replay);
    assert!(premature.is_err(), "old session emitted {premature:?}");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "current session verifies the replayed fill",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = event else {
        unreachable!()
    };

    assert_eq!(filled.client_order_id, cid);
    assert_eq!(filled.venue_order_id, venue_id);
    assert_eq!(
        filled.trade_id,
        TradeId::from("superseded-verification-trade")
    );
    tc.client.disconnect().await.unwrap();
}

async fn submit_without_ack(
    status: &str,
) -> (
    TestClient,
    RestState,
    (WsState, SocketReconnectRegistry),
    Value,
) {
    let rest = RestState::default();
    *rest.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    let ws = WsState::default();
    *ws.order_reply.lock().await = Some(json!({
        "error": {"code": 9000, "message": "Order confirmation timeout"},
    }));
    let registry = SocketReconnectRegistry::default();
    let mut tc =
        build_report_client_with_config(rest.clone(), ws.clone(), Some(&registry), |cfg| cfg).await;
    tc.client.connect().await.unwrap();
    let order = build_limit_order(
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("REST-UNACKED-SUBMIT"),
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let mut row = order_json_with(
        "rest-unacked-native",
        order.client_order_id().as_str(),
        "buy",
        "ETH-PERP",
        get_atomic_clock_realtime().get_time_ms() as i64,
        status,
    );
    row["filled_amount"] = json!("0");
    let mut rows = json!([row]);
    correlate_with_submit(&ws, &mut rows).await;
    (tc, rest, (ws, registry), rows[0].take())
}

async fn set_submit_recovery_history(
    rest: &RestState,
    mut row: Value,
    reused_label: bool,
    partial_cancel: bool,
    stale_snapshot: bool,
) {
    let error = if reused_label {
        json!({"code": 11006, "message": "Does not exist", "data": null})
    } else {
        json!({"code": -32602, "message": "Order lookup unavailable", "data": null})
    };

    *rest.get_order_response.lock().await = json!({"id": 1, "error": error});
    if stale_snapshot {
        *rest.get_order_response.lock().await = row.clone();
        row["order_status"] = json!("open");
        row["filled_amount"] = json!("0");
    }

    let mut orders = vec![row];
    if reused_label {
        let order = &orders[0];
        let mut foreign = order_json_with(
            "rest-reused-label",
            order["label"].as_str().unwrap(),
            "buy",
            "ETH-PERP",
            order["last_update_timestamp"].as_i64().unwrap(),
            "cancelled",
        );
        foreign["nonce"] = json!("0");
        if partial_cancel {
            foreign["order_status"] = json!("open");
            foreign["replaced_order_id"] = order["order_id"].clone();
            *rest.open_orders_response.lock().await =
                json!({"orders": [foreign], "subaccount_id": TEST_SUBACCOUNT});
        } else {
            orders.push(foreign);
        }
    }

    *rest.order_history_response.lock().await = json!({
        "orders": orders, "pagination": {"count": orders.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
}

async fn prove_submit_and_cancel(
    tc: &TestClient,
    rest: &RestState,
    ws: &WsState,
    order: &OrderAny,
) {
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    let venue_order_id = VenueOrderId::from("rest-proved-submit");
    let mut rows = json!([order_json_with(
        venue_order_id.as_str(),
        order.client_order_id().as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    )]);
    correlate_with_submit(ws, &mut rows).await;
    *rest.open_orders_response.lock().await =
        json!({"orders": rows, "subaccount_id": TEST_SUBACCOUNT});
    let status = tc.client.generate_mass_status(None).await.unwrap().unwrap();
    assert_eq!(
        status.order_reports()[&venue_order_id].client_order_id,
        Some(order.client_order_id())
    );

    tc.client
        .cancel_order(CancelOrder::new(
            order.trader_id(),
            Some(ClientId::from("DERIVE")),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until(
        || async { !ws.cancelled_orders.lock().await.is_empty() },
        "cancel for reconciled submit",
    )
    .await;
    assert_eq!(
        ws.cancelled_orders.lock().await[0]["order_id"],
        json!(venue_order_id.as_str())
    );
    assert!(ws.cancelled_labels.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_calls_private_cancel() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("ord-mock-1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_orders.lock().await.is_empty() }
        },
        "cancel posted",
    )
    .await;

    let posts = ws_state.cancelled_orders.lock().await;
    let body = &posts[0];
    assert_eq!(body["subaccount_id"].as_u64(), Some(TEST_SUBACCOUNT));
    assert_eq!(body["instrument_name"].as_str(), Some("ETH-PERP"));
    assert_eq!(body["order_id"].as_str(), Some("ord-mock-1"));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_trigger_order_calls_private_cancel_trigger_order() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-CXL-TRIGGER");
    *ws_state.cancel_trigger_reply.lock().await = Some(json!({"result": trigger_order_json_with(
        "trig-cancel-1", client_order_id.as_str(), "buy", "ETH-PERP", 1_700_000_002_000,
        "market", "cancelled", "3500", "3400", "mark", "stoploss",
    )}));
    let order = build_stop_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3400.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .expect("cache insert");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("trig-cancel-1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_trigger_orders.lock().await.is_empty() }
        },
        "private/cancel_trigger_order posted",
    )
    .await;

    let posts = ws_state.cancelled_trigger_orders.lock().await;
    let body = &posts[0];
    assert_eq!(body["subaccount_id"].as_u64(), Some(TEST_SUBACCOUNT));
    assert_eq!(body["order_id"].as_str(), Some("trig-cancel-1"));
    assert!(
        body.get("instrument_name").is_none(),
        "trigger cancel params must not include instrument_name",
    );
    assert!(
        ws_state.cancelled_orders.lock().await.is_empty(),
        "trigger cancel must not post private/cancel",
    );
    drop(posts);

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
        "OrderCanceled from trigger cancel response",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event {
        assert_eq!(canceled.client_order_id, client_order_id);
        assert_eq!(canceled.instrument_id, instrument_id);
        assert_eq!(
            canceled.venue_order_id.map(|id| id.to_string()),
            Some("trig-cancel-1".to_string()),
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::single(0)]
#[case::batch(1)]
#[case::side_all(2)]
#[case::all(3)]
#[tokio::test]
async fn test_cancel_trigger_uses_native_activation_before_cache_update(
    #[case] route: u8,
    #[values("pending", "order", "fill", "startup")] source: &str,
) {
    let state = RestState::default();
    let ws = WsState::default();
    let cid = ClientOrderId::from("TRIGGER-ACTIVATION");
    let native_id = VenueOrderId::from("trigger-activation-order");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let native = trigger_order_json_with(
        native_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "limit",
        if source == "startup" {
            "open"
        } else {
            "untriggered"
        },
        "3500",
        "3600",
        "mark",
        "stoploss",
    );

    state
        .get_order_responses
        .lock()
        .await
        .insert(native_id.to_string(), native.clone());
    *state.open_orders_response.lock().await = json!({"orders": if source == "startup" { vec![native.clone()] } else { vec![] }, "subaccount_id": TEST_SUBACCOUNT});
    *state.trigger_orders_response.lock().await = json!({"orders": if source == "startup" { vec![] } else { vec![native.clone()] }, "subaccount_id": TEST_SUBACCOUNT});
    let mut cancelled = native.clone();
    cancelled["order_status"] = json!("cancelled");
    *ws.cancel_trigger_reply.lock().await = Some(json!({"result": cancelled}));
    let mut tc = build_report_client(state, ws.clone()).await;
    if source != "startup" {
        tc.client.connect().await.unwrap();
    }

    let mut builder = OrderTestBuilder::new(OrderType::StopLimit);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3500.00"))
        .trigger_price(Price::from("3600.00"))
        .trigger_type(TriggerType::MarkPrice);
    let restored = accepted_order(builder.build(), native_id, AccountId::from("DERIVE-001"));
    add_order_to_cache(&tc.cache, restored, Some(ClientId::from("DERIVE")));
    tc.cache.borrow_mut().build_index();
    if source == "startup" {
        tc.client.connect().await.unwrap();
    } else {
        tc.client.start().unwrap();
    }

    observe_trigger_activation(&mut tc, &ws, native, source, cid, native_id).await;
    assert_eq!(
        tc.cache.borrow().order(&cid).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        tc.cache.borrow().order(&cid).unwrap().filled_qty(),
        Quantity::from("0.000")
    );

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        cid,
        Some(native_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    match route {
        0 => tc.client.cancel_order(cancel).unwrap(),
        1 => tc
            .client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                vec![cancel],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        2 | 3 => tc
            .client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                (route == 2).then_some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        _ => unreachable!(),
    }

    wait_until(
        || {
            let state = ws.clone();

            async move {
                if route == 3 {
                    !state.cancel_by_instrument_calls.lock().await.is_empty()
                } else {
                    !state.cancelled_orders.lock().await.is_empty()
                        || !state.cancelled_trigger_orders.lock().await.is_empty()
                }
            }
        },
        "native cancellation endpoint",
    )
    .await;

    let triggers = ws.cancelled_trigger_orders.lock().await;
    let ordinary = ws.cancelled_orders.lock().await;
    let instruments = ws.cancel_by_instrument_calls.lock().await;
    assert_eq!(triggers.len(), usize::from(source == "pending"));
    assert_eq!(
        ordinary.len(),
        usize::from(source != "pending" && route != 3)
    );
    assert_eq!(instruments.len(), usize::from(route == 3));

    for body in triggers.iter().chain(ordinary.iter()) {
        assert_eq!(body["subaccount_id"], json!(TEST_SUBACCOUNT));
        assert_eq!(body["order_id"], json!(native_id.as_str()));
    }

    assert!(ws.cancelled_labels.lock().await.is_empty());
    drop(triggers);
    drop(ordinary);
    drop(instruments);
    tc.client.disconnect().await.unwrap();
}

async fn observe_trigger_activation(
    tc: &mut TestClient,
    ws: &WsState,
    native: Value,
    source: &str,
    cid: ClientOrderId,
    native_id: VenueOrderId,
) {
    if source == "fill" {
        let mut trade = trade_json_with_label(
            "activation-fill",
            native_id.as_str(),
            "ETH-PERP",
            cid.as_str(),
        );
        trade["trade_amount"] = json!("0.3");
        ws.push_notification(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.trades"),
            &json!([trade]),
        ));
        let event = drain_until(
            &mut tc.rx,
            |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))),
            "native activation fill",
        )
        .await;

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = event else {
            unreachable!()
        };

        assert_eq!(fill.client_order_id, cid);
        assert_eq!(fill.venue_order_id, native_id);
        assert_eq!(fill.last_qty, Quantity::from("0.300"));
        assert_eq!(fill.order_type, OrderType::StopLimit);
    } else if source != "startup" {
        let mut observed = native;
        if source == "order" {
            observed["order_status"] = json!("open");
        }

        ws.push_notification(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.orders"),
            &json!([
                observed,
                order_json_with(
                    "activation-barrier",
                    "ACTIVATION-BARRIER",
                    "buy",
                    "ETH-PERP",
                    1_700_000_003_000,
                    "open"
                ),
            ]),
        ));
        let event = drain_until(
            &mut tc.rx,
            |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_))),
            "native activation barrier",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            unreachable!()
        };

        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from("activation-barrier")
        );
    }
}

#[rstest]
#[case::stale_pending(false)]
#[case::no_longer_pending(true)]
#[tokio::test]
async fn test_cancel_trigger_rechecks_activation_after_label_lookup(#[case] empty: bool) {
    let state = RestState::default();
    let ws = WsState::default();
    let mut tc = build_report_client(state.clone(), ws.clone()).await;
    tc.client.connect().await.unwrap();
    let cid = ClientOrderId::from("TRIGGER-LOOKUP-RACE");
    let native_id = VenueOrderId::from("trigger-lookup-race-order");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let mut builder = OrderTestBuilder::new(OrderType::StopLimit);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3500.00"))
        .trigger_price(Price::from("3600.00"))
        .trigger_type(TriggerType::MarkPrice);
    let mut order = builder.build();
    order
        .apply(OrderEventAny::Submitted(OrderSubmitted::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            AccountId::from("DERIVE-001"),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )))
        .unwrap();
    add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));
    tc.client.start().unwrap();
    let pending = trigger_order_json_with(
        native_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "limit",
        "untriggered",
        "3500",
        "3600",
        "mark",
        "stoploss",
    );
    let mut response = state.trigger_orders_response.lock().await;
    *response = json!({"orders": if empty { vec![] } else { vec![pending.clone()] }, "subaccount_id": TEST_SUBACCOUNT});
    tc.client
        .cancel_order(CancelOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until(
        || {
            let state = state.clone();
            async move { state.trigger_orders_calls.lock().await.len() == 3 }
        },
        "blocked trigger lookup",
    )
    .await;

    let mut activated = pending;
    activated["order_status"] = json!("open");
    ws.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([activated]),
    ));
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "activation before lookup response",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        unreachable!()
    };

    assert_eq!(accepted.client_order_id, cid);
    assert_eq!(accepted.venue_order_id, native_id);
    drop(response);
    wait_until(
        || {
            let state = ws.clone();
            async move { !state.cancelled_orders.lock().await.is_empty() }
        },
        "ordinary cancellation after activation",
    )
    .await;

    let ordinary = ws.cancelled_orders.lock().await;
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary[0]["order_id"], json!(native_id.as_str()));
    assert_eq!(ordinary[0]["subaccount_id"], json!(TEST_SUBACCOUNT));
    assert_eq!(ordinary[0]["instrument_name"], json!("ETH-PERP"));
    assert!(ws.cancelled_trigger_orders.lock().await.is_empty());
    assert!(ws.cancelled_labels.lock().await.is_empty());
    assert_eq!(
        tc.cache.borrow().order(&cid).unwrap().status(),
        OrderStatus::Submitted
    );
    assert_eq!(
        tc.cache.borrow().order(&cid).unwrap().venue_order_id(),
        None
    );
    drop(ordinary);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_cancel_trigger_order_without_venue_id_resolves_label() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-CXL-TRIGGER-BY-LABEL");

    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");
    *rest_state.trigger_orders_response.lock().await = json!({
        "orders": [trigger_order_json_with(
            "trig-resolved-by-label",
            client_order_id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "market",
            "untriggered",
            "3417",
            "3400",
            "mark",
            "stoploss",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    *ws_state.cancel_trigger_reply.lock().await = Some(json!({"result": trigger_order_json_with(
        "trig-resolved-by-label", client_order_id.as_str(), "buy", "ETH-PERP", 1_700_000_002_000,
        "market", "cancelled", "3500", "3400", "mark", "stoploss",
    )}));
    let order = build_stop_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3400.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .expect("cache insert");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
        "OrderCanceled from trigger resolved by label",
    )
    .await;
    let posts = ws_state.cancelled_trigger_orders.lock().await;

    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 3);
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0]["order_id"].as_str(),
        Some("trig-resolved-by-label")
    );
    assert!(ws_state.cancelled_labels.lock().await.is_empty());

    if let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event {
        assert_eq!(canceled.client_order_id, client_order_id);
        assert_eq!(
            canceled.venue_order_id.map(|id| id.to_string()),
            Some("trig-resolved-by-label".to_string()),
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(
    json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT}),
    "trigger order not found for client_order_id",
    1
)]
#[case(
    json!({"id": 1, "error": {"code": -32000, "message": "trigger lookup unavailable"}}),
    "failed to resolve trigger order by label",
    2
)]
#[tokio::test]
async fn test_cancel_trigger_order_without_venue_id_denies_lookup_failure(
    #[case] trigger_orders_response: Value,
    #[case] expected_reason: &str,
    #[case] expected_calls: usize,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();

    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");
    *rest_state.trigger_orders_response.lock().await = trigger_orders_response;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-CXL-TRIGGER-LOOKUP-FAIL");
    let order = build_stop_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3400.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .expect("cache insert");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::CancelDenied(_))),
        "OrderCancelDenied from trigger lookup",
    )
    .await;

    tc.client.disconnect().await.expect("disconnect");

    assert_eq!(
        rest_state.trigger_orders_calls.lock().await.len(),
        expected_calls + 2
    );
    assert!(ws_state.cancelled_trigger_orders.lock().await.is_empty());
    assert!(ws_state.cancelled_labels.lock().await.is_empty());

    if let ExecutionEvent::Order(OrderEventAny::CancelDenied(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert!(rejected.venue_order_id.is_none());
        assert!(rejected.reason.contains(expected_reason));
    } else {
        unreachable!();
    }
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_without_venue_id_only_cancels_label_on_requested_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-CXL-BY-LABEL");
    let eth_order = json!({"instrument_name": "ETH-PERP", "label": client_order_id.as_str()});
    let btc_order = json!({"instrument_name": "BTC-PERP", "label": client_order_id.as_str()});
    *ws_state.label_open_orders.lock().await = Some(vec![eth_order, btc_order.clone()]);
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_labels.lock().await.is_empty() }
        },
        "private/cancel_by_label posted",
    )
    .await;

    assert_eq!(
        *ws_state.cancelled_labels.lock().await,
        [json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "label": client_order_id.as_str(),
            "instrument_name": "ETH-PERP"
        })]
    );
    assert_eq!(
        *ws_state.label_open_orders.lock().await,
        Some(vec![btc_order])
    );
    assert!(ws_state.cancelled_orders.lock().await.is_empty());

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(event) if is_cancel_outcome(&event, client_order_id) => return Some(event),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "positive label cancel count must wait for venue notification, was {outcome:?}",
    );

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let canceled_frame = json!([order_json_with(
        "ord-canceled-by-label",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "cancelled",
    )]);
    ws_state.push_notification(make_subscription_frame(&orders_channel, &canceled_frame));
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report)) if report.client_order_id == Some(client_order_id)),
        "OrderCanceled after cancel_by_label",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Order(canceled)) = event {
        assert_eq!(canceled.client_order_id, Some(client_order_id));
        assert_eq!(canceled.order_status, OrderStatus::Canceled);
        assert_eq!(canceled.venue_order_id.to_string(), "ord-canceled-by-label",);
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_by_label_zero_count_emits_cancel_rejected() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_by_label_reply.lock().await = Some(
        serde_json::from_str(include_str!(
            "../../test_data/common/ws_cancel_by_label_zero.json"
        ))
        .expect("zero cancel-by-label fixture is valid JSON"),
    );
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let client_order_id = ClientOrderId::from("STRAT-CXL-BY-LABEL-ZERO");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        },
        "OrderCancelRejected for zero cancel-by-label count",
    )
    .await;

    assert_eq!(ws_state.cancelled_labels.lock().await.len(), 1);

    if let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert!(rejected.venue_order_id.is_none());
        assert_eq!(
            rejected.reason,
            "no open order matched the client_order_id label"
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::internal_error(json!({"error": {"code": -32603, "message": "Internal venue error"}}))]
#[case::order_confirmation_timeout(json!({"error": {"code": 9000, "message": "Order confirmation timeout"}}))]
#[case::engine_confirmation_timeout(json!({"error": {"code": 9001, "message": "Engine confirmation timeout"}}))]
#[case::unexpected_async_ack(json!({"result": {"cancelled_orders": -1}}))]
#[case::positional_zero(json!({"result": [0]}))]
#[tokio::test]
async fn test_cancel_order_by_label_ambiguous_response_does_not_emit_cancel_rejected(
    #[case] reply: Value,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_by_label_reply.lock().await = Some(reply);
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-CXL-BY-LABEL-AMBIGUOUS");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_labels.lock().await.is_empty() }
        },
        "private/cancel_by_label posted",
    )
    .await;

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(event) if is_cancel_outcome(&event, client_order_id) => return Some(event),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "ambiguous label cancel must wait for venue notification, was {outcome:?}",
    );

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let canceled_frame = json!([order_json_with(
        "ord-canceled-after-ambiguous-label",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "cancelled",
    )]);
    ws_state.push_notification(make_subscription_frame(&orders_channel, &canceled_frame));
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report)) if report.client_order_id == Some(client_order_id)),
        "OrderCanceled after ambiguous cancel-by-label",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Order(canceled)) = event {
        assert_eq!(canceled.client_order_id, Some(client_order_id));
        assert_eq!(canceled.order_status, OrderStatus::Canceled);
        assert_eq!(
            canceled.venue_order_id.to_string(),
            "ord-canceled-after-ambiguous-label",
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

fn is_cancel_outcome(event: &ExecutionEvent, client_order_id: ClientOrderId) -> bool {
    match event {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            report.client_order_id == Some(client_order_id) && report.order_status.is_closed()
        }
        ExecutionEvent::Order(event) => {
            event.client_order_id() == client_order_id
                && matches!(
                    event,
                    OrderEventAny::Canceled(_)
                        | OrderEventAny::CancelDenied(_)
                        | OrderEventAny::CancelRejected(_)
                )
        }
        _ => false,
    }
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_by_label_rejection_emits_cancel_rejected() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_by_label_reply.lock().await = Some(json!({
        "error": {"code": -32602, "message": "No order with label"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let client_order_id = ClientOrderId::from("STRAT-CXL-BY-LABEL-REJECT");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        },
        "OrderCancelRejected from cancel_by_label",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert!(rejected.venue_order_id.is_none());
        assert!(rejected.reason.contains("No order with label"));
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_without_side_sends_cancel_by_instrument_for_empty_book() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_by_instrument_reply.lock().await =
        Some(json!({"result": {"cancelled_orders": 0}}));
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancel_by_instrument_calls.lock().await.is_empty() }
        },
        "cancel_by_instrument posted",
    )
    .await;

    let posts = ws_state.cancel_by_instrument_calls.lock().await;
    assert_eq!(
        posts.as_slice(),
        &[json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "instrument_name": "ETH-PERP",
        })],
    );
    assert!(ws_state.cancelled_orders.lock().await.is_empty());
    assert!(ws_state.cancelled_trigger_orders.lock().await.is_empty());
    assert!(ws_state.cancel_all_calls.lock().await.is_empty());
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_without_side_cancels_matching_triggers() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let account_id = AccountId::from("DERIVE-001");
    let client_id = Some(ClientId::from("DERIVE"));
    add_order_to_cache(
        &tc.cache,
        accepted_order(
            build_stop_market_order(
                InstrumentId::from("ETH-PERP.DERIVE"),
                ClientOrderId::from("TRIGGER-ETH"),
                OrderSide::Buy,
                Price::from("3450.00"),
                Quantity::from("1.000"),
            ),
            VenueOrderId::from("trig-eth"),
            account_id,
        ),
        client_id,
    );
    add_order_to_cache(
        &tc.cache,
        accepted_order(
            build_stop_market_order(
                InstrumentId::from("BTC-PERP.DERIVE"),
                ClientOrderId::from("TRIGGER-BTC"),
                OrderSide::Sell,
                Price::from("66000.00"),
                Quantity::from("1.000"),
            ),
            VenueOrderId::from("trig-btc"),
            account_id,
        ),
        client_id,
    );
    add_order_to_cache(
        &tc.cache,
        accepted_order(
            build_limit_order(
                InstrumentId::from("ETH-PERP.DERIVE"),
                ClientOrderId::from("REGULAR-ETH"),
                OrderSide::Buy,
                Price::from("3500.00"),
                Quantity::from("1.000"),
            ),
            VenueOrderId::from("regular-eth"),
            account_id,
        ),
        client_id,
    );
    tc.cache.borrow_mut().build_index();

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move {
                !state.cancel_by_instrument_calls.lock().await.is_empty()
                    && !state.cancelled_trigger_orders.lock().await.is_empty()
            }
        },
        "trigger and instrument cancels posted",
    )
    .await;

    let request_methods = ws_state.request_methods.lock().await;
    let cancel_methods: Vec<_> = request_methods
        .iter()
        .flatten()
        .filter(|method| method.starts_with("private/cancel"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        cancel_methods,
        [
            "private/cancel_trigger_order",
            "private/cancel_by_instrument"
        ],
    );
    drop(request_methods);

    assert_eq!(
        ws_state.cancelled_trigger_orders.lock().await.as_slice(),
        &[json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "order_id": "trig-eth",
        })],
    );
    assert_eq!(
        ws_state.cancel_by_instrument_calls.lock().await.as_slice(),
        &[json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "instrument_name": "ETH-PERP",
        })],
    );
    assert!(ws_state.cancelled_orders.lock().await.is_empty());
    assert!(ws_state.cancel_all_calls.lock().await.is_empty());
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_trigger_failure_still_sends_cancel_by_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_trigger_reply.lock().await = Some(json!({
        "error": {"code": -32603, "message": "Internal venue error"}
    }));
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    add_order_to_cache(
        &tc.cache,
        accepted_order(
            build_stop_market_order(
                InstrumentId::from("ETH-PERP.DERIVE"),
                ClientOrderId::from("TRIGGER-ETH"),
                OrderSide::Buy,
                Price::from("3450.00"),
                Quantity::from("1.000"),
            ),
            VenueOrderId::from("trig-eth"),
            AccountId::from("DERIVE-001"),
        ),
        Some(ClientId::from("DERIVE")),
    );
    tc.cache.borrow_mut().build_index();

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move {
                !state.cancelled_trigger_orders.lock().await.is_empty()
                    && !state.cancel_by_instrument_calls.lock().await.is_empty()
            }
        },
        "trigger and instrument cancels posted",
    )
    .await;

    assert_eq!(
        ws_state.cancelled_trigger_orders.lock().await.as_slice(),
        &[json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "order_id": "trig-eth",
        })],
    );
    assert_eq!(
        ws_state.cancel_by_instrument_calls.lock().await.as_slice(),
        &[json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "instrument_name": "ETH-PERP",
        })],
    );

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(event)) => return Some(event),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "cancel-all failure must not emit a per-order event, was {outcome:?}",
    );
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(OrderSide::Buy, "buy-eth", "trig-buy-eth")]
#[case(OrderSide::Sell, "sell-eth", "trig-sell-eth")]
#[tokio::test]
async fn test_cancel_all_orders_side_filter_iterates_matching_open_orders(
    #[case] side: OrderSide,
    #[case] regular_order_id: &str,
    #[case] trigger_order_id: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let other_instrument_id = InstrumentId::from("BTC-PERP.DERIVE");
    let account_id = AccountId::from("DERIVE-001");
    let other_account_id = AccountId::from("DERIVE-OTHER");
    let client_id = Some(ClientId::from("DERIVE"));
    let other_client_id = Some(ClientId::from("DERIVE-OTHER"));

    let regular_orders = [
        (
            "L-BUY-ETH",
            "buy-eth",
            OrderSide::Buy,
            instrument_id,
            account_id,
            client_id,
        ),
        (
            "L-SELL-ETH",
            "sell-eth",
            OrderSide::Sell,
            instrument_id,
            account_id,
            client_id,
        ),
        (
            "L-BUY-BTC",
            "buy-btc",
            OrderSide::Buy,
            other_instrument_id,
            account_id,
            client_id,
        ),
        (
            "L-BUY-OTHER-ACCOUNT",
            "buy-other-account",
            OrderSide::Buy,
            instrument_id,
            other_account_id,
            client_id,
        ),
        (
            "L-SELL-OTHER-ACCOUNT",
            "sell-other-account",
            OrderSide::Sell,
            instrument_id,
            other_account_id,
            client_id,
        ),
        (
            "L-BUY-OTHER-CLIENT",
            "buy-other-client",
            OrderSide::Buy,
            instrument_id,
            account_id,
            other_client_id,
        ),
        (
            "L-SELL-UNCLAIMED",
            "sell-unclaimed",
            OrderSide::Sell,
            instrument_id,
            account_id,
            None,
        ),
    ];

    for (order_id, venue_order_id, order_side, instrument, account, owner) in regular_orders {
        add_order_to_cache(
            &tc.cache,
            accepted_order(
                build_limit_order(
                    instrument,
                    ClientOrderId::from(order_id),
                    order_side,
                    Price::from("3500.00"),
                    Quantity::from("1.000"),
                ),
                VenueOrderId::from(venue_order_id),
                account,
            ),
            owner,
        );
    }

    for (order_id, venue_order_id, order_side) in [
        ("T-BUY-ETH", "trig-buy-eth", OrderSide::Buy),
        ("T-SELL-ETH", "trig-sell-eth", OrderSide::Sell),
    ] {
        add_order_to_cache(
            &tc.cache,
            accepted_order(
                build_stop_market_order(
                    instrument_id,
                    ClientOrderId::from(order_id),
                    order_side,
                    Price::from("3450.00"),
                    Quantity::from("1.000"),
                ),
                VenueOrderId::from(venue_order_id),
                account_id,
            ),
            client_id,
        );
    }

    tc.cache.borrow_mut().build_index();

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        Some(side),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move {
                !state.cancelled_orders.lock().await.is_empty()
                    && !state.cancelled_trigger_orders.lock().await.is_empty()
            }
        },
        "filtered cancels posted",
    )
    .await;

    let posts = ws_state.cancelled_orders.lock().await;
    assert_eq!(posts.len(), 1, "expected exactly one filtered cancel");
    let body = &posts[0];
    assert_eq!(body["order_id"].as_str(), Some(regular_order_id));
    assert_eq!(body["instrument_name"].as_str(), Some("ETH-PERP"));
    drop(posts);
    assert_eq!(
        ws_state.cancelled_trigger_orders.lock().await.as_slice(),
        &[json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "order_id": trigger_order_id,
        })],
    );
    assert!(ws_state.cancel_by_instrument_calls.lock().await.is_empty(),);
    assert!(ws_state.cancel_all_calls.lock().await.is_empty());
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(Some(OrderSide::Buy), OrderType::Limit)]
#[case(None, OrderType::StopMarket)]
#[tokio::test]
async fn test_cancel_all_orders_missing_cached_venue_id_fails_closed(
    #[case] order_side: Option<OrderSide>,
    #[case] order_type: OrderType,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let build_order = |client_order_id| match order_type {
        OrderType::Limit => build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        OrderType::StopMarket => build_stop_market_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3450.00"),
            Quantity::from("1.000"),
        ),
        _ => unreachable!(),
    };

    let account_id = AccountId::from("DERIVE-001");
    let client_id = Some(ClientId::from("DERIVE"));
    let valid = accepted_order(
        build_order(ClientOrderId::from("VALID")),
        VenueOrderId::from("valid-venue-id"),
        account_id,
    );
    let mut missing = accepted_order(
        build_order(ClientOrderId::from("MISSING")),
        VenueOrderId::from("removed-venue-id"),
        account_id,
    );

    match &mut missing {
        OrderAny::Limit(order) => order.venue_order_id = None,
        OrderAny::StopMarket(order) => order.venue_order_id = None,
        _ => unreachable!(),
    }

    add_order_to_cache(&tc.cache, valid, client_id);
    add_order_to_cache(&tc.cache, missing, client_id);
    tc.cache.borrow_mut().build_index();

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        order_side,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(ws_state.cancelled_orders.lock().await.is_empty());
    assert!(ws_state.cancelled_trigger_orders.lock().await.is_empty());
    assert!(ws_state.cancel_by_instrument_calls.lock().await.is_empty());
    assert!(ws_state.cancel_all_calls.lock().await.is_empty());
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::gtc(TimeInForce::Gtc, false)]
#[case::post_only(TimeInForce::Gtc, true)]
#[case::ioc(TimeInForce::Ioc, false)]
#[case::fok(TimeInForce::Fok, false)]
#[tokio::test]
async fn test_modify_order_posts_replace_and_emits_order_updated(
    #[values(false, true)] cancel_on_disconnect: bool,
    #[case] time_in_force: TimeInForce,
    #[case] post_only: bool,
) {
    let rest_state = RestState::default();
    rest_state.get_order_responses.lock().await.insert(
        "ord-stale-1".to_string(),
        order_json_with(
            "ord-stale-1",
            "STRAT-MOD-1",
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "open",
        ),
    );
    let ws_state = WsState::default();

    let mut tc = build_client_with_config(rest_state, ws_state.clone(), None, |mut config| {
        config.cancel_on_disconnect = cancel_on_disconnect;
        config
    })
    .await;

    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-1");
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
        time_in_force,
        post_only,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    // Drain the initial account-state event emitted at connect.
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-stale-1")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3505.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Updated(_))),
        "OrderUpdated event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event {
        assert_eq!(updated.client_order_id, client_order_id);
        assert_eq!(updated.quantity, Quantity::from("2.000"));
        assert_eq!(updated.price, Some(Price::from("3505.00")));
        // Mock response carries `order.order_id = ord-replaced-1`.
        assert_eq!(
            updated.venue_order_id.map(|v| v.as_str().to_string()),
            Some("ord-replaced-1".to_string()),
        );
    } else {
        unreachable!();
    }

    // Exactly one replace request was sent, with the stale id in the cancel
    // clause and the new quantity/price in the signed envelope.
    let replaces = ws_state.replace_orders.lock().await;
    assert_eq!(replaces.len(), 1, "expected exactly one replace request");
    let body = &replaces[0];
    assert_eq!(body["order_id_to_cancel"].as_str(), Some("ord-stale-1"));
    assert_eq!(body["instrument_name"].as_str(), Some("ETH-PERP"));
    assert_eq!(body["direction"].as_str(), Some("buy"));
    assert_eq!(body["amount"].as_str(), Some("2.000"));
    assert_eq!(body["limit_price"].as_str(), Some("3505.00"));
    assert_eq!(body["label"].as_str(), Some("STRAT-MOD-1"));

    let expected_mmp = if cancel_on_disconnect && time_in_force == TimeInForce::Gtc {
        Some(json!(true))
    } else if post_only {
        Some(json!(false))
    } else {
        None
    };

    assert_eq!(body.get("mmp"), expected_mmp.as_ref());
    assert!(body["signature"].as_str().unwrap().starts_with("0x"));
    // The legacy cancel-only fallback must not fire any more.
    assert!(ws_state.cancelled_orders.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_denies_missing_cached_order_with_canonical_reason() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state).await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-MISSING");

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-missing-cache")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3505.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_))),
        "OrderModifyDenied event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::ModifyDenied(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert_eq!(rejected.reason, ORDER_NOT_FOUND);
        assert_eq!(
            rejected.venue_order_id.map(|v| v.as_str().to_string()),
            Some("ord-missing-cache".to_string()),
        );
    } else {
        unreachable!();
    }

    tc.client.stop().expect("stop");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_suppresses_replace_cancel_leg() {
    // Regression: Derive's `private/replace` cancels the old order and opens a
    // new one under the same label. The `.orders` channel pushes the old
    // order's cancellation, which must NOT terminate the order: `modify_order`
    // rebinds it to the replacement via OrderUpdated, and the cancel-of-old leg
    // is suppressed. Mirrors the Hyperliquid GH-3827 cancel-replace handling.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-SUPPRESS");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    // Submit to register the tracked identity, then accept via an `.orders`
    // Open frame so the order binds to venue_order_id `ord-stale-1`.
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-stale-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted",
    )
    .await;

    // Modify: the default replace reply rebinds to `ord-replaced-1`.
    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-stale-1")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3505.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");
    let updated = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Updated(_))),
        "OrderUpdated",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = updated {
        assert_eq!(
            updated.venue_order_id.map(|v| v.as_str().to_string()),
            Some("ord-replaced-1".to_string()),
        );
    } else {
        unreachable!();
    }

    // The venue now pushes the replace's cancel-of-old leg on the `.orders`
    // channel. With the order rebound to `ord-replaced-1`, this stale cancel of
    // `ord-stale-1` must be suppressed (no OrderCanceled).
    let cancel_frame = json!([order_json_with(
        "ord-stale-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "cancelled",
    )]);
    ws_state.push_notification(make_subscription_frame(&orders_channel, &cancel_frame));

    let canceled = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Canceled(_))) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await;

    assert!(
        canceled.is_err(),
        "the replace's cancel-of-old leg must not emit OrderCanceled",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_preserves_original_on_rejected_child_before_rpc_response() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.replace_reply.lock().await = Some(json!({
        "error": {"code": 11008, "message": "Post only order cannot cross the market"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-EARLY-REJECT");
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
        TimeInForce::Gtc,
        true,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-before-replace",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted",
    )
    .await;

    let mut rejected_order = order_json_with(
        "ord-replacement-rejected",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "rejected",
    );
    rejected_order["replaced_order_id"] = json!("ord-before-replace");
    rejected_order["cancel_reason"] = json!("Post only order cannot cross the market");
    rejected_order["time_in_force"] = json!("post_only");
    *ws_state.replace_notification_before_reply.lock().await = Some(make_subscription_frame(
        &orders_channel,
        &json!([rejected_order]),
    ));

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-before-replace")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3505.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))
            )
        },
        "definitive command rejection after unaccepted child",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert_eq!(
            rejected.venue_order_id,
            Some(VenueOrderId::from("ord-before-replace"))
        );
        assert_eq!(
            rejected.reason,
            "11008: Post only order cannot cross the market"
        );
    } else {
        unreachable!();
    }

    let late_terminal = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(
                    OrderEventAny::Updated(_) | OrderEventAny::Rejected(_),
                )) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await;

    assert!(
        late_terminal.is_err(),
        "a rejected child must not update or reject the original order",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_accepts_replacement_open_before_rpc_response() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {"code": 9000, "message": "Order confirmation timeout"}
    }));
    *ws_state.replace_reply.lock().await = Some(json!({
        "result": {
            "order": order_json_with(
                "ord-replaced-1",
                "STRAT-O-1",
                "buy",
                "ETH-PERP",
                1_700_000_003_000_i64,
                "open",
            ),
            "cancelled_order": order_json_with(
                "ord-before-replace",
                "STRAT-O-1",
                "buy",
                "ETH-PERP",
                1_700_000_002_000_i64,
                "cancelled",
            ),
        },
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-O-1");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-before-replace",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted",
    )
    .await;

    let mut replacement_order = order_json_with(
        "ord-replaced-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "open",
    );
    replacement_order["replaced_order_id"] = json!("ord-before-replace");
    let replacement_frame = json!([replacement_order]);
    *ws_state.replace_notification_before_reply.lock().await =
        Some(make_subscription_frame(&orders_channel, &replacement_frame));

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-before-replace")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3505.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let mut duplicate_accepted = false;

    let updated = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Accepted(_))) => {
                    duplicate_accepted = true;
                }
                Some(ExecutionEvent::Order(OrderEventAny::Updated(updated))) => return updated,
                Some(_) => {}
                None => panic!("event channel closed before OrderUpdated"),
            }
        }
    })
    .await
    .expect("OrderUpdated after replacement Open frame");

    assert!(
        !duplicate_accepted,
        "replacement emitted a second OrderAccepted"
    );
    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from("ord-replaced-1"))
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_unexpected_response_shape_does_not_emit_updated() {
    let rest_state = RestState::default();
    rest_state.get_order_responses.lock().await.insert(
        "ord-stale-ambig".to_string(),
        order_json_with(
            "ord-stale-ambig",
            "STRAT-MOD-AMBIG",
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "open",
        ),
    );
    let ws_state = WsState::default();
    // Venue returned `result: {}` with no coherent replace outcome. The typed
    // handle rejects the inconsistent fields as a `Serde` error. A response the
    // client cannot trust leaves the replace outcome ambiguous (the venue may
    // have applied it), so the adapter emits no terminal event and lets
    // reconciliation settle the order rather than rebinding to a stale VOI or
    // falsely rejecting a live order.
    *ws_state.replace_reply.lock().await = Some(json!({"result": {}}));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-AMBIG");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-stale-ambig")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3501.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    // Replace must still post even though the response shape is unexpected.
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.replace_orders.lock().await.is_empty() }
        },
        "replace posted",
    )
    .await;

    // No OrderUpdated (would rebind a stale VOI) and no ModifyRejected (would
    // falsely reject a possibly-live order): the ambiguous outcome is silent.
    let terminal = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(
                    OrderEventAny::Updated(_) | OrderEventAny::ModifyRejected(_),
                )) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await;

    assert!(
        terminal.is_err(),
        "malformed replace result must not emit a terminal modify event",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_partial_replace_failure_emits_cancelled_once() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.replace_reply.lock().await = Some(json!({
        "result": {
            "order": null,
            "cancelled_order": order_json_with(
                "ord-partial-old",
                "STRAT-MOD-PARTIAL",
                "buy",
                "ETH-PERP",
                1_700_000_002_000_i64,
                "cancelled",
            ),
            "create_order_error": {
                "code": 10001,
                "message": "insufficient margin",
            },
        },
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-PARTIAL");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-partial-old",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));
    let _ = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted",
    )
    .await;

    let cancel_frame = json!([order_json_with(
        "ord-partial-old",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "cancelled",
    )]);
    *ws_state.replace_notification_before_reply.lock().await =
        Some(make_subscription_frame(&orders_channel, &cancel_frame));

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-partial-old")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3505.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
        "OrderCanceled after partial replace",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Canceled(cancelled)) = event else {
        unreachable!();
    };

    assert_eq!(cancelled.client_order_id, client_order_id);
    assert_eq!(
        cancelled.venue_order_id,
        Some(VenueOrderId::from("ord-partial-old")),
    );

    let duplicate_terminal = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(
                    OrderEventAny::Canceled(_)
                    | OrderEventAny::Updated(_)
                    | OrderEventAny::ModifyRejected(_),
                )) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await;

    assert!(
        duplicate_terminal.is_err(),
        "partial replace must emit exactly one terminal order event",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_jsonrpc_rejection_emits_modify_rejected() {
    let rest_state = RestState::default();
    rest_state.get_order_responses.lock().await.insert(
        "ord-stale-rej".to_string(),
        order_json_with(
            "ord-stale-rej",
            "STRAT-MOD-REJ",
            "sell",
            "ETH-PERP",
            1_700_000_001_000,
            "open",
        ),
    );
    let ws_state = WsState::default();
    // Venue surfaces a structured JSON-RPC error envelope.
    *ws_state.replace_reply.lock().await = Some(json!({
        "error": {"code": -32602, "message": "Invalid params"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-REJ");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-stale-rej")),
        Some(Quantity::from("0.500")),
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))),
        "OrderModifyRejected event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) = event {
        let reason = rejected.reason.as_str();
        assert!(
            reason.contains("-32602") && reason.contains("Invalid params"),
            "unexpected reject reason: {reason}",
        );
        assert_eq!(
            rejected.venue_order_id.map(|v| v.as_str().to_string()),
            Some("ord-stale-rej".to_string()),
        );
    } else {
        unreachable!();
    }

    // One replace request, no OrderUpdated should land.
    let replaces = ws_state.replace_orders.lock().await;
    assert_eq!(replaces.len(), 1, "expected exactly one replace request");

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::internal_error(-32603)]
#[case::order_confirmation_timeout(9000)]
#[case::engine_confirmation_timeout(9001)]
#[tokio::test]
async fn test_modify_order_jsonrpc_ambiguous_does_not_emit_modify_rejected(#[case] code: i64) {
    let rest_state = RestState::default();
    rest_state.get_order_responses.lock().await.insert(
        "ord-stale-retry".to_string(),
        order_json_with(
            "ord-stale-retry",
            "STRAT-MOD-RETRY",
            "sell",
            "ETH-PERP",
            1_700_000_001_000,
            "open",
        ),
    );
    let ws_state = WsState::default();
    *ws_state.replace_reply.lock().await = Some(json!({
        "error": {"code": code, "message": "Internal venue error"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-RETRY");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("ord-stale-retry")),
        Some(Quantity::from("0.500")),
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.replace_orders.lock().await.is_empty() }
        },
        "replace posted",
    )
    .await;

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))) => {
                    return Some("unexpected OrderModifyRejected on retryable code");
                }
                Some(ExecutionEvent::Order(OrderEventAny::Updated(_))) => {
                    return Some("unexpected OrderUpdated on retryable code");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "retryable JSON-RPC code must not emit a terminal modify event, was {outcome:?}",
    );

    assert_eq!(ws_state.replace_orders.lock().await.len(), 1);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::no_venue_order_id(None, true, "venue_order_id is required")]
#[case::order_not_in_cache(Some(VenueOrderId::from("ord-x")), false, "order not found in cache")]
#[tokio::test]
async fn test_modify_order_denies_invalid_command(
    #[case] venue_order_id: Option<VenueOrderId>,
    #[case] pre_insert_order: bool,
    #[case] reason_fragment: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-INVALID");

    if pre_insert_order {
        let order = build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        );
        tc.cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .expect("cache insert");
    }

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        venue_order_id,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_))),
        "OrderModifyDenied event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::ModifyDenied(rejected)) = event {
        assert!(
            rejected.reason.contains(reason_fragment),
            "expected reason to contain `{reason_fragment}`, was `{}`",
            rejected.reason.as_str(),
        );
    } else {
        unreachable!();
    }

    assert!(
        ws_state.replace_orders.lock().await.is_empty(),
        "validation failure must not post to the venue",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_denies_trigger_order() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MOD-TRIGGER");
    let order = build_limit_if_touched_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3700.00"),
        Price::from("3600.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .expect("cache insert");

    let cmd = ModifyOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("trig-mod-1")),
        Some(Quantity::from("2.000")),
        Some(Price::from("3710.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.modify_order(cmd).expect("modify_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_))),
        "OrderModifyDenied event",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::ModifyDenied(rejected)) = event {
        assert_eq!(
            rejected.reason,
            "Derive trigger orders cannot be modified; cancel and resubmit",
        );
        assert_eq!(
            rejected.venue_order_id.map(|v| v.as_str().to_string()),
            Some("trig-mod-1".to_string()),
        );
    } else {
        unreachable!();
    }

    assert!(
        ws_state.replace_orders.lock().await.is_empty(),
        "trigger modify must not post private/replace",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::owner("S-1", false, false)]
#[case::other_strategy("SUPERVISOR-2", false, false)]
#[case::other_strategy_after_private_acceptance("SUPERVISOR-2", true, false)]
#[case::other_strategy_individual_first("S-1", true, true)]
#[tokio::test]
async fn test_batch_cancel_orders_routes_each_order_by_its_current_binding(
    #[case] caller: &str,
    #[case] private_acceptance: bool,
    #[case] individual_first: bool,
) {
    let rest = RestState::default();
    let ws = WsState::default();
    let mut tc = build_client(rest.clone(), ws.clone()).await;
    tc.client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let order = build_limit_order(
        instrument_id,
        ClientOrderId::from("STRAT-O-1"),
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    add_order_to_cache(&tc.cache, order.clone(), Some(ClientId::from("DERIVE")));

    let instrument_response = if !private_acceptance || individual_first {
        Some(rest.get_instrument_response.lock().await)
    } else {
        None
    };

    let rpc_reply = ws.write_reply_delay.lock().await;
    if private_acceptance {
        *ws.order_notification_before_reply.lock().await = Some(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.orders"),
            &json!([sample_order_json()]),
        ));
    }

    let caller = StrategyId::from(caller);

    let cancel = |label: &str, venue_id: Option<&str>| {
        CancelOrder::new(
            order.trader_id(),
            Some(ClientId::from("DERIVE")),
            caller,
            instrument_id,
            ClientOrderId::from(label),
            venue_id.map(VenueOrderId::from),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    };

    tc.client.submit_order(submit_cmd(&order)).unwrap();

    let label = order.client_order_id();

    let instrument_response = if individual_first {
        tc.client
            .cancel_order(CancelOrder {
                strategy_id: StrategyId::from("SUPERVISOR-2"),
                ..cancel(label.as_str(), None)
            })
            .unwrap();

        drop(instrument_response);
        None
    } else {
        instrument_response
    };

    let is_accepted =
        |ev: &ExecutionEvent| matches!(ev, ExecutionEvent::Order(OrderEventAny::Accepted(_)));

    let accepted = if private_acceptance {
        Some(drain_until(&mut tc.rx, is_accepted, "accepted before submit reply").await)
    } else {
        None
    };

    let venue_id = private_acceptance.then_some("ord-mock-1");
    let duplicate = cancel(label.as_str(), venue_id);
    let duplicate_id = duplicate.command_id;
    let mut cancels = vec![
        cancel("known", Some("ord-known")),
        cancel("untracked", None),
    ];

    if !individual_first {
        cancels.push(cancel(label.as_str(), venue_id));
    }

    cancels.push(duplicate);

    let cmd = BatchCancelOrders::new(
        order.trader_id(),
        Some(ClientId::from("DERIVE")),
        caller,
        instrument_id,
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.batch_cancel_orders(cmd).unwrap();

    let denied = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::CancelDenied(_))),
        "duplicate batch cancel denied before submit reply",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = denied else {
        unreachable!()
    };

    assert_eq!(denied.client_order_id, label);
    assert_eq!(denied.strategy_id, order.strategy_id());
    assert_eq!(denied.causation_id, Some(duplicate_id));
    assert_eq!(
        ws.submitted_orders.lock().await.len(),
        usize::from(private_acceptance)
    );
    drop(instrument_response);
    drop(rpc_reply);

    wait_until(
        || async {
            ws.cancelled_orders.lock().await.len() == 2
                && !ws.cancelled_labels.lock().await.is_empty()
        },
        "known and newly accepted orders canceled by ID and untracked order by label",
    )
    .await;

    let accepted = match accepted {
        Some(event) => event,
        None => drain_until(&mut tc.rx, is_accepted, "pending order accepted").await,
    };

    let ExecutionEvent::Order(accepted) = accepted else {
        unreachable!()
    };

    let accepted_order = tc.cache.borrow_mut().update_order(&accepted).unwrap();
    let venue_id = accepted_order.venue_order_id().unwrap();
    assert_eq!(accepted_order.client_order_id(), label);
    assert_eq!(venue_id, VenueOrderId::from("ord-mock-1"));

    let mut ids: Vec<_> = ws
        .cancelled_orders
        .lock()
        .await
        .iter()
        .map(|body| body["order_id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["ord-known", "ord-mock-1"]);
    assert_eq!(
        *ws.cancelled_labels.lock().await,
        [json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "label": "untracked",
            "instrument_name": "ETH-PERP"
        })]
    );

    let mut native = rest.get_order_responses.lock().await[venue_id.as_str()].clone();
    native["order_status"] = json!("cancelled");
    native["last_update_timestamp"] = json!(1_700_000_002_000_i64);
    ws.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([native]),
    ));
    let canceled = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
        "pending batch item canceled",
    )
    .await;

    let ExecutionEvent::Order(canceled) = canceled else {
        unreachable!()
    };

    let closed_order = tc.cache.borrow_mut().update_order(&canceled).unwrap();

    assert_eq!(closed_order.client_order_id(), label);
    assert_eq!(closed_order.venue_order_id(), Some(venue_id));
    assert_eq!(closed_order.status(), OrderStatus::Canceled);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::cache_only(false)]
#[case::tracked(true)]
#[tokio::test]
async fn test_batch_cancel_duplicate_denial_uses_order_owner(#[case] tracked: bool) {
    let ws = WsState::default();
    let mut tc = build_client(RestState::default(), ws.clone()).await;
    tc.client.connect().await.unwrap();

    let client_id = Some(ClientId::from("DERIVE"));
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("CACHE-ONLY");
    let venue_order_id = VenueOrderId::from("cache-only-order");
    let order = accepted_order(
        build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        venue_order_id,
        AccountId::from("DERIVE-001"),
    );
    add_order_to_cache(&tc.cache, order.clone(), client_id);
    if tracked {
        tc.client.register_external_order(
            client_order_id,
            venue_order_id,
            instrument_id,
            order.strategy_id(),
            UnixNanos::default(),
        );
    }

    let cancel = |strategy_id| {
        CancelOrder::new(
            order.trader_id(),
            client_id,
            strategy_id,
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

    let caller = StrategyId::from("SUPERVISOR-2");
    let reply = ws.cancel_reply.lock().await;
    tc.client.cancel_order(cancel(caller)).unwrap();
    wait_until(
        || async { !ws.cancelled_orders.lock().await.is_empty() },
        "individual cancel at venue",
    )
    .await;

    let duplicate = cancel(caller);
    let duplicate_id = duplicate.command_id;

    let pending = OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        client_order_id,
        order.account_id(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_order_id),
        Some(duplicate_id),
    );

    tc.cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending))
        .unwrap();
    tc.client
        .batch_cancel_orders(BatchCancelOrders::new(
            order.trader_id(),
            client_id,
            caller,
            instrument_id,
            vec![duplicate],
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let denial = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::CancelDenied(_))),
        "duplicate batch cancel denied while the individual reply is held",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::CancelDenied(denial)) = denial else {
        unreachable!()
    };

    assert_eq!(denial.causation_id, Some(duplicate_id));
    let cached = tc
        .cache
        .borrow_mut()
        .update_order(&OrderEventAny::CancelDenied(denial))
        .unwrap();
    assert_eq!(cached.status(), OrderStatus::Accepted);
    assert!(!cached.has_pending_cancel_command());

    drop(reply);
    tc.client.disconnect().await.unwrap();
    assert_eq!(
        *ws.cancelled_orders.lock().await,
        [json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "instrument_name": "ETH-PERP",
            "order_id": venue_order_id.as_str(),
        })]
    );
    assert!(ws.cancelled_labels.lock().await.is_empty());
}

#[rstest]
#[case::venue_id(Some(VenueOrderId::from("ord-mock-1")))]
#[case::client_label(None)]
#[tokio::test]
async fn test_query_order_emits_order_status_report(#[case] venue_order_id: Option<VenueOrderId>) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = QueryOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("STRAT-O-1"),
        venue_order_id,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.query_order(cmd).expect("query_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_))),
        "OrderStatusReport event",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event {
        let mut expected = OrderStatusReport::new(
            AccountId::from("DERIVE-001"),
            InstrumentId::from("ETH-PERP.DERIVE"),
            None,
            VenueOrderId::from("ord-mock-1"),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("1"),
            Quantity::from("0"),
            UnixNanos::from(1_700_000_000_000_000_000),
            UnixNanos::from(1_700_000_001_000_000_000),
            report.ts_init,
            Some(report.report_id),
        )
        .with_client_order_id(ClientOrderId::from("STRAT-O-1"))
        .with_price(Price::from("3500"));
        expected.avg_px = Some(dec!(3500));
        assert_eq!(*report, expected);
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::missing_label("UNKNOWN", "ETH-PERP.DERIVE", false)]
#[case::instrument_mismatch("STRAT-O-1", "BTC-PERP.DERIVE", false)]
#[case::malformed_response("STRAT-O-1", "ETH-PERP.DERIVE", true)]
#[tokio::test]
async fn test_query_order_by_label_does_not_emit_invalid_report(
    #[case] label: &str,
    #[case] instrument: &str,
    #[case] malformed: bool,
) {
    let rest_state = RestState::default();
    if malformed {
        *rest_state.open_orders_response.lock().await = json!({});
    }

    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.expect("connect succeeds");
    tc.client
        .query_order(QueryOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            InstrumentId::from(instrument),
            ClientOrderId::from(label),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .expect("query_order succeeds");

    wait_until_async(
        || async { !rest_state.open_orders_calls.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            if let Some(ExecutionEvent::Report(ExecutionReport::Order(report))) = tc.rx.recv().await
            {
                return report;
            }
        }
    })
    .await;

    assert!(outcome.is_err(), "unexpected report: {outcome:?}");
    assert_eq!(rest_state.open_orders_calls.lock().await.len(), 1);
    assert!(rest_state.get_order_calls.lock().await.is_empty());
    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("failed_to_fetch")]
#[case("missing_currency")]
#[case("null_health")]
#[case("invalid_position")]
#[tokio::test]
async fn test_exec_client_incomplete_snapshot_emits_no_account_state(#[case] invalid: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut subaccount = sample_subaccount_json();
    match invalid {
        "failed_to_fetch" => subaccount["failed_to_fetch"] = json!(true),
        "missing_currency" => {
            subaccount.as_object_mut().unwrap().remove("currency");
        }
        "null_health" => subaccount["initial_margin"] = Value::Null,
        "invalid_position" => {
            subaccount["positions"] =
                json!([sample_position_json("ETH-PERP", "0.0000000000000000001")]);
        }
        _ => unreachable!(),
    }

    *rest_state.subaccount_response.lock().await = subaccount;
    let mut tc = build_client(rest_state.clone(), ws_state).await;

    let err = tc
        .client
        .connect()
        .await
        .expect_err("incomplete account must reject startup");

    assert!(
        err.to_string()
            .contains("failed initial Derive account state refresh")
    );
    assert!(!tc.client.is_connected());
    assert_eq!(rest_state.get_subaccount_calls.lock().await.len(), 1);

    while let Ok(event) = tc.rx.try_recv() {
        assert!(
            !matches!(event, ExecutionEvent::Account(_)),
            "incomplete snapshot emits no account state"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_exec_client_unknown_order_status_preserves_account_state() {
    let rest = RestState::default();
    let mut subaccount = sample_subaccount_json();
    subaccount["collaterals"][0]["amount"] = json!("1234.56");
    subaccount["positions_value"] = json!("150");
    subaccount["positions_initial_margin"] = json!("-25");
    subaccount["positions_maintenance_margin"] = json!("-10");
    subaccount["open_orders_margin"] = json!("-5");
    let known = serde_json::from_value::<DeriveSubaccount>(subaccount.clone()).unwrap();
    let (_, _, expected_info) = parse_derive_subaccount_to_balances(&known).unwrap();
    let mut order = sample_order_json();
    order["order_status"] = json!("unknown");
    subaccount["open_orders"] = json!([order]);
    *rest.subaccount_response.lock().await = subaccount;
    let mut tc = build_report_client(rest.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let connected = tc.client.is_connected();
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "authoritative account state",
    )
    .await;

    let ExecutionEvent::Account(state) = event else {
        unreachable!()
    };

    tc.client.disconnect().await.unwrap();

    assert!(connected);
    assert_eq!(state.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(state.account_type, AccountType::Margin);
    assert_eq!(state.base_currency, None);
    assert!(state.is_reported);
    assert_eq!(
        state.balances,
        vec![
            AccountBalance::from_total_and_locked(dec!(1234.56), dec!(0), Currency::USDC())
                .unwrap()
        ]
    );
    assert_eq!(
        state.margins,
        vec![MarginBalance::new(
            Money::from_decimal(dec!(180), Currency::USD()).unwrap(),
            Money::from_decimal(dec!(160), Currency::USD()).unwrap(),
            None,
        )]
    );
    assert_eq!(state.info, Some(expected_info));
}

#[rstest]
#[tokio::test]
async fn test_exec_client_preserves_account_projection_with_unsupported_portfolio_instruments() {
    let rest_state = RestState::default();
    let mut subaccount: Value = serde_json::from_str(include_str!(
        "../../test_data/common/http_subaccount_unknown_variants.json"
    ))
    .unwrap();
    subaccount["open_orders"].as_array_mut().unwrap().remove(1);
    subaccount["subaccount_id"] = json!(TEST_SUBACCOUNT);
    for order in subaccount["open_orders"].as_array_mut().unwrap() {
        order["subaccount_id"] = json!(TEST_SUBACCOUNT);
    }

    let expected_positions = serde_json::to_value(
        serde_json::from_value::<Vec<DerivePosition>>(subaccount["positions"].clone()).unwrap(),
    )
    .unwrap();
    let mut definition = sample_instrument_json();
    definition["instrument_type"] = json!("structured");
    *rest_state.get_instrument_response.lock().await = definition;
    *rest_state.subaccount_response.lock().await = subaccount;
    let mut tc = build_report_client(rest_state, WsState::default()).await;
    let error = tc
        .client
        .connect()
        .await
        .expect_err("unsupported required instrument must block connection");
    assert!(format!("{error:#}").contains("unsupported required Derive portfolio instrument"));
    assert!(!tc.client.is_connected());
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "open-variant account state",
    )
    .await;

    let ExecutionEvent::Account(state) = event else {
        unreachable!()
    };

    assert_eq!(
        state.balances,
        vec![AccountBalance::from_total_and_locked(dec!(1000), dec!(0), Currency::USDC()).unwrap()]
    );
    assert_eq!(state.margins.len(), 1);
    assert_eq!(
        state.margins[0].initial,
        Money::from_decimal(dec!(150), Currency::USD()).unwrap()
    );
    assert_eq!(
        state.margins[0].maintenance,
        Money::from_decimal(dec!(80), Currency::USD()).unwrap()
    );
    let info = state.info.unwrap();
    assert_eq!(info["margin_type"], "PM3");
    assert_eq!(info["manager_id"], 12);
    assert_eq!(info["currency"], json!(["ETH", "BTC"]));
    assert_eq!(info["collaterals"][0]["asset_type"], "unknown");
    assert_eq!(info["net_initial_margin"], "905");
    assert_eq!(info["net_maintenance_margin"], "925");

    let retained = tc
        .client
        .http_client()
        .get_subaccount(&DeriveGetSubaccountParams::new(TEST_SUBACCOUNT))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(retained.positions).unwrap(),
        expected_positions
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("balance", false)]
#[case("balance", true)]
#[case("reconnect", false)]
#[case("reconnect", true)]
#[tokio::test]
async fn test_incomplete_snapshot_refresh_emits_no_account_or_mass_status(
    #[case] trigger: &str,
    #[case] malformed: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_client_with_config(
        rest_state.clone(),
        ws_state.clone(),
        Some(&registry),
        |config| config,
    )
    .await;
    tc.client.connect().await.expect("connect succeeds");
    drain_initial_account_state(&mut tc).await;
    let mut snapshot = sample_subaccount_json();
    snapshot["margin_type"] = json!("PM2");
    if malformed {
        snapshot["mm_credits"] = Value::Null;
    } else {
        snapshot["failed_to_fetch"] = json!(true);
    }

    *rest_state.subaccount_response.lock().await = snapshot;

    if trigger == "balance" {
        ws_state.push_notification(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.balances"),
            &json!([{"name": "USDC", "new_balance": "1000", "previous_balance": "999", "update_type": "asset_deposit"}]),
        ));
    } else {
        let handle = registry
            .handle(ClientId::from("DERIVE"), Ustr::from("derive-user-streams"))
            .unwrap();
        assert_eq!(
            handle.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted
        );
    }

    wait_until(
        || {
            let rest_state = rest_state.clone();
            async move { rest_state.get_subaccount_calls.lock().await.len() == 3 }
        },
        "rejected refreshed snapshot requested",
    )
    .await;

    let event = tokio::time::timeout(Duration::from_millis(100), tc.rx.recv()).await;

    assert!(
        event.is_err(),
        "rejected refresh must emit no execution event"
    );
    assert_eq!(rest_state.get_subaccount_calls.lock().await.len(), 3);
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);
    assert!(rest_state.order_history_calls.lock().await.is_empty());
    assert!(rest_state.trade_history_calls.lock().await.is_empty());
    assert!(rest_state.positions_calls.lock().await.is_empty());
    assert!(tc.client.is_connected());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("failed_to_fetch")]
#[case("null_order")]
#[tokio::test]
async fn test_query_account_incomplete_snapshot_emits_no_account_state(#[case] invalid: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");
    drain_initial_account_state(&mut tc).await;
    let mut subaccount = sample_subaccount_json();
    if invalid == "failed_to_fetch" {
        subaccount["failed_to_fetch"] = json!(true);
    } else {
        let mut order = sample_order_json();
        order["amount"] = Value::Null;
        subaccount["open_orders"] = json!([order]);
    }

    *rest_state.subaccount_response.lock().await = subaccount;
    let calls_before = rest_state.get_subaccount_calls.lock().await.len();

    tc.client
        .query_account(QueryAccount::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            AccountId::from("DERIVE-001"),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until(
        || {
            let rest = rest_state.clone();
            async move { rest.get_subaccount_calls.lock().await.len() == calls_before + 1 }
        },
        "account query completed",
    )
    .await;

    let event = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Account(state)) => return Some(state),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        event.is_err(),
        "incomplete query snapshot must emit no account state"
    );
    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("SM")]
#[case("PM2")]
#[case("PM2-next")]
#[tokio::test]
async fn test_query_account_emits_account_state_event(#[case] margin_type: &str) {
    let subaccount = {
        let mut value = sample_subaccount_json();
        value["margin_type"] = json!(margin_type);
        value["manager_id"] = json!(57);
        value["risk_universe_id"] = json!(19);
        value["positions_initial_margin"] = json!("3.125");
        value["positions_maintenance_margin"] = json!("3.905");
        value["positions_value"] = json!("6.25");
        value["open_orders_margin"] = json!("-0.01");
        value["mm_credits"] = json!("0.123456789123");
        value["projected_margin_change"] = json!("-0.987654321987");
        value
    };

    let rest_state = RestState::default();
    *rest_state.subaccount_response.lock().await = subaccount;
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");
    // Drain the initial account-state event emitted at connect time so the
    // explicit query_account event below is the one we inspect.
    let _initial = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let cmd = QueryAccount::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        AccountId::from("DERIVE-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.query_account(cmd).expect("query_account Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "AccountState event",
    )
    .await;

    if let ExecutionEvent::Account(state) = event {
        assert_eq!(state.account_id, AccountId::from("DERIVE-001"));
        assert_eq!(state.account_type, AccountType::Margin);
        assert_eq!(state.base_currency, None);
        assert!(state.is_reported);
        assert_eq!(state.balances.len(), 1);
        assert_eq!(state.balances[0].total.as_decimal(), dec!(1000));
        assert_eq!(state.balances[0].locked.as_decimal(), dec!(0));
        assert_eq!(state.balances[0].free.as_decimal(), dec!(1000));
        assert_eq!(state.margins.len(), 1);
        assert_eq!(state.margins[0].initial.as_decimal(), dec!(3.14));
        assert_eq!(state.margins[0].maintenance.as_decimal(), dec!(2.34));
        assert_eq!(state.balances[0].total.currency, Currency::USDC());
        assert_eq!(state.margins[0].initial.currency, Currency::USD());
        assert_eq!(state.margins[0].maintenance.currency, Currency::USD());
        assert_eq!(state.margins[0].instrument_id, None);
        let info = state.info.expect("account state carries risk info");
        assert_eq!(info["currency"], json!(["ETH", "BTC"]));
        assert_eq!(info["margin_type"], margin_type);
        assert_eq!(info["manager_id"], 57);
        assert_eq!(info["risk_universe_id"], 19);
        assert_eq!(info["positions_initial_margin"], "3.125");
        assert_eq!(info["positions_maintenance_margin"], "3.905");
        assert_eq!(info["positions_value"], "6.25");
        assert_eq!(info["open_orders_margin"], "-0.01");
        assert_eq!(info["mm_credits"], "0.123456789123");
        assert_eq!(info["projected_margin_change"], "-0.987654321987");
        assert_eq!(info.get("net_initial_margin"), Some(&json!("100")));
        assert_eq!(info.get("net_maintenance_margin"), Some(&json!("50")));
    } else {
        unreachable!();
    }

    let calls = rest_state.get_subaccount_calls.lock().await;
    // At least one call (connect refresh) plus the explicit query.
    assert!(calls.len() >= 2);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("SM")]
#[case("PM2")]
#[tokio::test]
async fn test_balance_subscription_refreshes_authoritative_account_state(
    #[case] margin_type: &str,
) {
    let rest_state = RestState::default();
    let mut subaccount = sample_subaccount_json();
    subaccount["margin_type"] = json!(margin_type);
    *rest_state.subaccount_response.lock().await = subaccount;
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");
    drain_initial_account_state(&mut tc).await;

    let mut updated_subaccount = sample_subaccount_json();
    updated_subaccount["margin_type"] = json!(margin_type);
    updated_subaccount["collaterals"][0]["amount"] = json!("1250");
    updated_subaccount["collaterals"][0]["mark_value"] = json!("1250");
    updated_subaccount["collaterals_value"] = json!("1250");
    updated_subaccount["subaccount_value"] = json!("1250");
    *rest_state.subaccount_response.lock().await = updated_subaccount;

    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.balances"),
        &json!([{
            "name": "USDC",
            "new_balance": "1250",
            "previous_balance": "1000",
            "update_type": "asset_deposit",
        }]),
    ));

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Account(_)),
        "balance refresh AccountState",
    )
    .await;

    if let ExecutionEvent::Account(state) = event {
        assert_eq!(state.info.as_ref().unwrap()["margin_type"], margin_type);
        assert_eq!(state.margins[0].initial.currency, Currency::USD());
        assert_eq!(state.balances.len(), 1);
        assert_eq!(state.balances[0].total.as_decimal(), dec!(1250));
        assert_eq!(state.balances[0].locked.as_decimal(), dec!(0));
        assert_eq!(state.balances[0].free.as_decimal(), dec!(1250));
    } else {
        unreachable!();
    }

    assert!(rest_state.get_subaccount_calls.lock().await.len() >= 2);

    tc.client.disconnect().await.expect("disconnect");
}

async fn build_report_client(rest_state: RestState, ws_state: WsState) -> TestClient {
    build_report_client_with_config(rest_state, ws_state, None, |config| config).await
}

async fn build_report_client_with_config(
    rest_state: RestState,
    ws_state: WsState,
    registry: Option<&SocketReconnectRegistry>,
    configure: impl FnOnce(DeriveExecutionClientConfig) -> DeriveExecutionClientConfig,
) -> TestClient {
    let tc = build_client_with_config(rest_state, ws_state, registry, configure).await;
    let mut definitions = Vec::new();

    for symbol in ["ETH-PERP", "BTC-PERP", "SOL-PERP"] {
        let mut definition = sample_instrument_json();
        definition["instrument_name"] = json!(symbol);
        definitions.push(definition);
    }

    for (symbol, kind) in [("ETH-20260626-3500-C", "C"), ("ETH-20260626-3500-P", "P")] {
        definitions.push(option_instrument_json(symbol, kind, "3500"));
    }

    for definition in definitions {
        let raw: DeriveInstrument = serde_json::from_value(definition).unwrap();
        let native = parse_derive_instrument_any(&raw, UnixNanos::default())
            .unwrap()
            .unwrap();
        tc.client.cache_instrument(raw).unwrap();
        tc.cache.borrow_mut().add_instrument(native).unwrap();
    }

    tc
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn test_report_request_rejects_missing_active_metadata(
    #[case] order_report: bool,
    #[values(None, Some(vec![]), Some(vec![InstrumentId::from("UNLOADED-PERP.DERIVE")]))]
    load_ids: Option<Vec<InstrumentId>>,
) {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [order_json_with("ord-missing-metadata", "L-MISSING", "buy", "UNLOADED-PERP", 1_700_000_001_000, "open")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [sample_position_json("UNLOADED-PERP", "0.3")], "subaccount_id": TEST_SUBACCOUNT,
    });

    if load_ids.as_ref().is_some_and(|ids| !ids.is_empty()) {
        rest_state.open_orders_response.lock().await["orders"]
            .as_array_mut()
            .unwrap()
            .insert(
                0,
                order_json_with(
                    "outside-active",
                    "OUTSIDE-ACTIVE",
                    "sell",
                    "OUTSIDE-PERP",
                    1_700_000_001_001,
                    "open",
                ),
            );
        rest_state.positions_response.lock().await["positions"]
            .as_array_mut()
            .unwrap()
            .insert(0, sample_position_json("OUTSIDE-PERP", "0.7"));
    }

    let mut tc = build_client_with_config(
        rest_state.clone(),
        WsState::default(),
        None,
        |mut config| {
            config.load_ids = load_ids;
            config
        },
    )
    .await;

    tc.client.connect().await.unwrap();
    let error = if order_report {
        tc.client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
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
            .unwrap_err()
    } else {
        tc.client
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap_err()
    };

    assert_eq!(
        error.to_string(),
        "missing Derive instrument metadata for UNLOADED-PERP.DERIVE"
    );
    assert_eq!(rest_state.get_instrument_calls.lock().await.len(), 0);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_load_ids_targeted_probe_does_not_infer_absence() {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [
            order_json_with("outside", "SHARED-LABEL", "buy", "UNLOADED-PERP", 1_700_000_001_000, "open"),
            order_json_with("inside", "SHARED-LABEL", "buy", "ETH-PERP", 1_700_000_001_001, "open"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    let mut tc = build_client_with_config(
        rest_state.clone(),
        WsState::default(),
        None,
        |mut config| {
            config.load_ids = Some(vec![InstrumentId::from("ETH-PERP.DERIVE")]);
            config
        },
    )
    .await;

    tc.client.connect().await.unwrap();

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(ClientOrderId::from("SHARED-LABEL")),
        None,
        None,
        None,
        None,
    );

    let error = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Derive order probe returned an instrument outside reconciliation scope"
    );
    assert_eq!(rest_state.get_instrument_calls.lock().await.len(), 0);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::unbounded(None)]
#[case::bounded(Some(10_000_000))]
#[tokio::test]
async fn test_mass_status_load_ids_filters_mixed_records(
    #[case] lookback: Option<u64>,
    #[values(false, true)] missing_history: bool,
) {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [
            order_json_with("outside-open", "SHARED", "sell", "UNLOADED-PERP", 1_700_000_001_000, "open"),
            order_json_with("inside-open", "SHARED", "buy", "ETH-PERP", 1_700_000_001_001, "open"),
            order_json_with("cached-outside", "CACHED", "sell", "BTC-PERP", 1_700_000_001_002, "open"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut history = vec![
        order_json_with(
            "outside-history",
            "OUTSIDE-HISTORY",
            "buy",
            "UNLOADED-PERP",
            1_700_000_002_000,
            "filled",
        ),
        order_json_with(
            "inside-history",
            "INSIDE-HISTORY",
            "buy",
            "ETH-PERP",
            1_700_000_002_001,
            "filled",
        ),
    ];
    let mut trades = vec![
        trade_json_with_label(
            "outside-trade",
            "outside-history",
            "UNLOADED-PERP",
            "OUTSIDE-HISTORY",
        ),
        trade_json_with_label(
            "inside-trade",
            "inside-history",
            "ETH-PERP",
            "INSIDE-HISTORY",
        ),
    ];

    if missing_history {
        history.push(order_json_with(
            "missing-history",
            "MISSING-HISTORY",
            "buy",
            "EXPIRED-PERP",
            1_700_000_002_002,
            "filled",
        ));
        trades.push(trade_json_with_label(
            "missing-trade",
            "missing-history",
            "EXPIRED-PERP",
            "MISSING-HISTORY",
        ));
    }

    *rest_state.order_history_response.lock().await = json!({
        "pagination": {"count": history.len(), "num_pages": 1},
        "orders": history, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "pagination": {"count": trades.len(), "num_pages": 1},
        "trades": trades, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [
            sample_position_json("UNLOADED-PERP", "1.2"),
            sample_position_json("ETH-PERP", "0.3"),
            sample_position_json("BTC-PERP", "0.4"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    let mut tc = build_client_with_config(
        rest_state.clone(),
        WsState::default(),
        None,
        |mut config| {
            config.load_ids = Some(vec![
                InstrumentId::from("ETH-PERP.DERIVE"),
                InstrumentId::from("EXPIRED-PERP.DERIVE"),
            ]);
            config
        },
    )
    .await;

    for symbol in ["ETH-PERP", "BTC-PERP"] {
        let mut definition = sample_instrument_json();
        definition["instrument_name"] = json!(symbol);
        let raw = serde_json::from_value(definition).unwrap();
        tc.client.cache_instrument(raw).unwrap();
    }

    tc.client.connect().await.unwrap();
    let open = tc
        .client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            UUID4::new(),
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
    let positions = tc
        .client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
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
    let mass = tc
        .client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(open.len(), 1);
    assert_eq!(open[0].venue_order_id, VenueOrderId::from("inside-open"));
    assert_eq!(open[0].client_order_id, Some(ClientOrderId::from("SHARED")));
    assert_eq!(positions.len(), 1);
    assert_eq!(
        positions[0].instrument_id,
        InstrumentId::from("ETH-PERP.DERIVE")
    );
    assert_eq!(positions[0].quantity.as_decimal(), dec!(0.3));
    assert_eq!(
        mass.reports_complete(),
        !missing_history || lookback.is_none()
    );
    assert_eq!(
        mass.order_reports().len(),
        if missing_history { 3 } else { 2 }
    );
    assert_eq!(
        mass.fill_reports().len(),
        if missing_history { 2 } else { 1 }
    );
    let inside = &mass.order_reports()[&VenueOrderId::from("inside-history")];
    assert_eq!(inside.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
    assert_eq!(
        inside.client_order_id,
        Some(ClientOrderId::from("INSIDE-HISTORY"))
    );
    let fill = &mass.fill_reports()[&VenueOrderId::from("inside-history")][0];
    assert_eq!(fill.trade_id, TradeId::from("inside-trade"));
    assert_eq!(fill.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
    assert!(
        !mass
            .order_reports()
            .contains_key(&VenueOrderId::from("outside-open"))
    );
    assert!(
        !mass
            .order_reports()
            .contains_key(&VenueOrderId::from("cached-outside"))
    );
    assert!(
        !mass
            .order_reports()
            .contains_key(&VenueOrderId::from("outside-history"))
    );
    assert!(
        !mass
            .fill_reports()
            .contains_key(&VenueOrderId::from("outside-history"))
    );
    let mass_positions: Vec<_> = mass
        .position_reports()
        .values()
        .flatten()
        .map(|report| (report.instrument_id, report.quantity.as_decimal()))
        .collect();
    assert_eq!(
        mass_positions,
        vec![(InstrumentId::from("ETH-PERP.DERIVE"), dec!(0.3))]
    );
    assert_eq!(rest_state.get_instrument_calls.lock().await.len(), 0);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::unbounded(None)]
#[case::bounded(Some(10_000_000))]
#[tokio::test]
async fn test_mass_status_missing_historical_metadata_preserves_rows_incomplete(
    #[case] lookback: Option<u64>,
    #[values(None, Some(vec![]), Some(vec![InstrumentId::from("EXPIRED-PERP.DERIVE")]))]
    load_ids: Option<Vec<InstrumentId>>,
) {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with("ord-unloaded-history", "L-HIST-MISSING", "buy", "EXPIRED-PERP", 1_700_000_002_000, "filled")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-unloaded-history", "ord-unloaded-history", "EXPIRED-PERP")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });

    let mut tc = build_client_with_config(
        rest_state.clone(),
        WsState::default(),
        None,
        |mut config| {
            config.load_ids = load_ids;
            config
        },
    )
    .await;

    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mass.reports_complete(), lookback.is_none());
    assert_eq!(mass.order_reports().len(), 1);
    assert_eq!(
        mass.order_reports()[&VenueOrderId::from("ord-unloaded-history")].instrument_id,
        InstrumentId::from("EXPIRED-PERP.DERIVE")
    );
    assert_eq!(mass.fill_reports().len(), 1);
    assert_eq!(
        mass.fill_reports()[&VenueOrderId::from("ord-unloaded-history")][0].trade_id,
        TradeId::from("trade-unloaded-history")
    );
    assert_eq!(rest_state.get_instrument_calls.lock().await.len(), 0);
    assert_eq!(mass.position_reports().len(), 0);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_open_only_includes_trigger_orders() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Distinct payloads so the routing branch is observable.
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [order_json_with(
            "from-open", "L-OPEN", "buy", "ETH-PERP", 1_700_000_001_000, "open",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with(
            "from-history", "L-HIST", "buy", "ETH-PERP", 1_700_000_001_000, "filled",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");
    *rest_state.trigger_orders_response.lock().await = json!({
        "orders": [trigger_order_json_with(
            "from-trigger",
            "L-TRIGGER",
            "sell",
            "ETH-PERP",
            1_700_000_001_500,
            "market",
            "untriggered",
            "3582",
            "3600",
            "mark",
            "stoploss",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_order_status_reports(&cmd)
        .await
        .expect("reports");
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].venue_order_id.as_str(), "from-open");
    assert_eq!(reports[1].venue_order_id.as_str(), "from-trigger");
    assert_eq!(reports[1].order_type, OrderType::StopMarket);
    assert_eq!(reports[1].order_status, OrderStatus::Accepted);
    assert_eq!(reports[1].trigger_price, Some(Price::from("3600")));
    assert!(!rest_state.open_orders_calls.lock().await.is_empty());
    assert!(!rest_state.trigger_orders_calls.lock().await.is_empty());
    assert!(rest_state.order_history_calls.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::unbounded(false)]
#[case::bounded(true)]
#[tokio::test]
async fn test_generate_order_status_reports_history_path_when_not_open_only(#[case] bounded: bool) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [order_json_with(
            "from-open", "L-OPEN", "buy", "ETH-PERP", 1_700_000_001_000, "open",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with(
            "from-history", "L-HIST", "buy", "ETH-PERP", 1_700_000_001_000, "filled",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        bounded.then_some(UnixNanos::from(1_700_000_002_000_000_000_u64)),
        bounded.then_some(UnixNanos::from(1_700_000_004_000_000_000_u64)),
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_order_status_reports(&cmd)
        .await
        .expect("reports");

    let expected_ids = if bounded {
        vec!["from-open"]
    } else {
        vec!["from-history", "from-open"]
    };

    assert_eq!(
        reports
            .iter()
            .map(|report| report.venue_order_id.as_str())
            .collect::<Vec<_>>(),
        expected_ids
    );
    let calls = rest_state.order_history_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["page_size"].as_u64(), Some(500));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_paginates_across_multiple_pages() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.order_history_pages.lock().await = vec![
        json!({
            "orders": [order_json_with(
                "order-page-1", "L-PAGE-1", "buy", "ETH-PERP", 1_700_000_000_500, "filled",
            )],
            "pagination": {"count": 2, "num_pages": 2},
            "subaccount_id": TEST_SUBACCOUNT,
        }),
        json!({
            "orders": [order_json_with(
                "order-page-2", "L-PAGE-2", "sell", "ETH-PERP", 1_700_000_001_500, "filled",
            )],
            "pagination": {"count": 2, "num_pages": 2},
            "subaccount_id": TEST_SUBACCOUNT,
        }),
    ];
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(UnixNanos::from(1_700_000_000_000_123_456_u64)),
        Some(UnixNanos::from(1_700_000_002_000_999_999_u64)),
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_order_status_reports(&cmd)
        .await
        .expect("reports");

    let mut venue_order_ids: Vec<&str> = reports
        .iter()
        .map(|report| report.venue_order_id.as_str())
        .collect();
    venue_order_ids.sort_unstable();
    assert_eq!(
        venue_order_ids,
        vec!["ord-mock-1", "order-page-1", "order-page-2"]
    );

    let calls = rest_state.order_history_calls.lock().await;
    assert_eq!(calls.len(), 2, "must request both pages");
    assert_eq!(calls[0]["page"].as_u64(), Some(1));
    assert_eq!(calls[0]["page_size"].as_u64(), Some(500));
    assert_eq!(calls[0]["from_timestamp"].as_i64(), Some(1_700_000_000_000));
    assert_eq!(calls[0]["to_timestamp"].as_i64(), Some(1_700_000_002_000));
    assert_eq!(calls[1]["page"].as_u64(), Some(2));
    assert_eq!(calls[1]["page_size"].as_u64(), Some(500));
    assert_eq!(calls[1]["from_timestamp"].as_i64(), Some(1_700_000_000_000));
    assert_eq!(calls[1]["to_timestamp"].as_i64(), Some(1_700_000_002_000));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_open_only_ignores_time_window() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [
            order_json_with("early", "E", "buy", "ETH-PERP", 100, "open"),
            order_json_with("middle", "M", "buy", "ETH-PERP", 200, "open"),
            order_json_with("late", "L", "buy", "ETH-PERP", 300, "open"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(UnixNanos::from(150_000_000_u64)), // 150 ms
        Some(UnixNanos::from(250_000_000_u64)), // 250 ms
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_order_status_reports(&cmd)
        .await
        .expect("reports");
    assert_eq!(
        reports
            .iter()
            .map(|report| report.venue_order_id.as_str())
            .collect::<Vec<_>>(),
        vec!["early", "middle", "late"],
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::status_report(false)]
#[case::query_order(true)]
#[tokio::test]
async fn test_generate_order_status_report_falls_back_to_history_by_label(
    #[case] query_order: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    let mut filled_order = order_json_with(
        "ord-hist-1",
        "STRAT-LABEL",
        "sell",
        "ETH-PERP",
        1_700_000_001_000,
        "filled",
    );
    filled_order["amount"] = json!("1.25");
    filled_order["filled_amount"] = json!("1.25");
    *rest_state.order_history_pages.lock().await = vec![
        json!({
            "orders": [order_json_with(
                "ord-unrelated", "OTHER-LABEL", "buy", "ETH-PERP", 1_700_000_000_500, "filled",
            )],
            "pagination": {"count": 2, "num_pages": 2},
            "subaccount_id": TEST_SUBACCOUNT,
        }),
        json!({
            "orders": [filled_order],
            "pagination": {"count": 2, "num_pages": 2},
            "subaccount_id": TEST_SUBACCOUNT,
        }),
    ];
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(ClientOrderId::from("STRAT-LABEL")),
        None,
        None,
        None,
        None,
    );

    let report = if query_order {
        query_order_report(&mut tc, &cmd).await
    } else {
        tc.client
            .generate_order_status_report(&cmd)
            .await
            .expect("report")
            .expect("some")
    };

    let mut expected = OrderStatusReport::new(
        AccountId::from("DERIVE-001"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        VenueOrderId::from("ord-hist-1"),
        Some(OrderSide::Sell),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1.25"),
        Quantity::from("1.25"),
        UnixNanos::from(1_700_000_000_000_000_000),
        UnixNanos::from(1_700_000_001_000_000_000),
        report.ts_init,
        Some(report.report_id),
    )
    .with_client_order_id(ClientOrderId::from("STRAT-LABEL"))
    .with_price(Price::from("3500"));
    expected.avg_px = Some(dec!(3500));
    assert_eq!(report, expected);
    assert!(rest_state.get_order_calls.lock().await.is_empty());
    assert_eq!(rest_state.open_orders_calls.lock().await.len(), 1);
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 3);
    assert_eq!(
        *rest_state.order_history_calls.lock().await,
        vec![
            json!({"subaccount_id": TEST_SUBACCOUNT, "page": 1, "page_size": 500, "instrument_name": "ETH-PERP"}),
            json!({"subaccount_id": TEST_SUBACCOUNT, "page": 2, "page_size": 500, "instrument_name": "ETH-PERP"}),
        ],
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::status_report(false)]
#[case::query_order(true)]
#[tokio::test]
async fn test_generate_order_status_report_finds_trigger_order_by_label_before_history(
    #[case] query_order: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with(
            "ord-hist-1", "STRAT-TRIG-LABEL", "buy", "ETH-PERP", 1, "filled",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");
    *rest_state.trigger_orders_response.lock().await = json!({
        "orders": [trigger_order_json_with(
            "trig-label-1",
            "STRAT-TRIG-LABEL",
            "sell",
            "ETH-PERP",
            1_700_000_001_000,
            "limit",
            "untriggered",
            "3700",
            "3800",
            "mark",
            "takeprofit",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(ClientOrderId::from("STRAT-TRIG-LABEL")),
        None,
        None,
        None,
        None,
    );

    let report = if query_order {
        query_order_report(&mut tc, &cmd).await
    } else {
        tc.client
            .generate_order_status_report(&cmd)
            .await
            .expect("report")
            .expect("some")
    };

    let expected = OrderStatusReport::new(
        AccountId::from("DERIVE-001"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        VenueOrderId::from("trig-label-1"),
        Some(OrderSide::Sell),
        OrderType::LimitIfTouched,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        Quantity::from("1"),
        Quantity::from("0"),
        UnixNanos::from(1_700_000_000_000_000_000),
        UnixNanos::from(1_700_000_001_000_000_000),
        report.ts_init,
        Some(report.report_id),
    )
    .with_client_order_id(ClientOrderId::from("STRAT-TRIG-LABEL"))
    .with_price(Price::from("3700"))
    .with_trigger_price(Price::from("3800"))
    .with_trigger_type(TriggerType::MarkPrice);
    assert_eq!(report, expected);
    assert!(!rest_state.open_orders_calls.lock().await.is_empty());
    assert!(!rest_state.trigger_orders_calls.lock().await.is_empty());
    assert!(
        rest_state.order_history_calls.lock().await.is_empty(),
        "trigger match must skip order history",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_errors_on_instrument_mismatch() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Default get_order response has instrument_name = "ETH-PERP"; ask for BTC.
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("BTC-PERP.DERIVE")),
        None,
        Some(VenueOrderId::from("ord-mock-1")),
        None,
        None,
        None,
    );

    let error = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .expect_err("instrument mismatch must not report venue absence");
    assert_eq!(
        error.to_string(),
        "Derive order ord-mock-1 is for ETH-PERP but report requested BTC-PERP.DERIVE",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_errors_without_order_identity() {
    let mut tc = build_report_client(RestState::default(), WsState::default()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
    );

    let error = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .expect_err("missing order identity must not report venue absence");
    assert_eq!(
        error.to_string(),
        "Derive generate_order_status_report requires venue_order_id or client_order_id",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_returns_none_when_order_is_absent() {
    let rest_state = RestState::default();
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(ClientOrderId::from("ABSENT-LABEL")),
        None,
        None,
        None,
        None,
    );

    let report = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .expect("venue absence is not a lookup failure");
    assert_eq!(report, None);
    assert_eq!(
        *rest_state.order_history_calls.lock().await,
        vec![json!({
            "subaccount_id": TEST_SUBACCOUNT,
            "page": 1,
            "page_size": 500,
            "instrument_name": "ETH-PERP",
        })],
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_filters_by_venue_order_id() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [
            sample_trade_json("trade-a", "ord-1", "ETH-PERP"),
            sample_trade_json("", "ord-1", "ETH-PERP"),
            sample_trade_json("trade-b", "ord-2", "ETH-PERP"),
        ],
        "pagination": {"count": 3, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(VenueOrderId::from("ord-2")),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc.client.generate_fill_reports(cmd).await.expect("fills");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].trade_id.as_str(), "trade-b");
    assert_eq!(reports[0].venue_order_id.as_str(), "ord-2");

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::trade_id("", "ord-identity")]
#[case::order_id("trade-identity", "")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_missing_execution_identity(
    #[case] trade_id: &str,
    #[case] order_id: &str,
    #[values(false, true)] bounded: bool,
    #[values(false, true)] filter_order: bool,
    #[values(false, true)] include_valid: bool,
) {
    let state = RestState::default();
    let mut trades = vec![sample_trade_json(trade_id, order_id, "ETH-PERP")];
    if include_valid {
        trades.push(sample_trade_json("trade-valid", "ord-identity", "ETH-PERP"));
    }

    *state.trade_history_response.lock().await = json!({
        "trades": trades, "pagination": {"count": trades.len(), "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let start = bounded.then_some(UnixNanos::from(1_700_000_000_000_000_000));
    let end = bounded.then_some(UnixNanos::from(1_700_000_003_000_000_000));
    let result = tc
        .client
        .generate_fill_reports(GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETH-PERP.DERIVE")),
            filter_order.then_some(VenueOrderId::from("ord-identity")),
            start,
            end,
            None,
            None,
            None,
        ))
        .await;
    tc.client.disconnect().await.unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        "incomplete Derive fill report coverage"
    );
    let calls = state.trade_history_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["instrument_name"], json!("ETH-PERP"));
    assert_eq!(
        calls[0].get("from_timestamp"),
        bounded.then_some(&json!(1_700_000_000_000_i64))
    );
    assert_eq!(
        calls[0].get("to_timestamp"),
        bounded.then_some(&json!(1_700_000_003_000_i64))
    );
}

#[rstest]
#[case::trade_id("", "ord-identity")]
#[case::order_id("trade-identity", "")]
#[tokio::test]
async fn test_mass_status_missing_execution_identity_never_completes_history(
    #[case] trade_id: &str,
    #[case] order_id: &str,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
    #[values(false, true)] include_valid: bool,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await = json!({
        "orders": [order_json_with("ord-identity", "STRAT-O-1", "buy", "ETH-PERP", 1_700_000_001_000, "open")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.positions_response.lock().await = json!({
        "positions": [sample_position_json("ETH-PERP", "0.3")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut trades = vec![sample_trade_json(trade_id, order_id, "ETH-PERP")];
    if include_valid {
        trades.push(sample_trade_json("trade-valid", "ord-identity", "ETH-PERP"));
    }

    *state.trade_history_response.lock().await = json!({
        "trades": trades, "pagination": {"count": trades.len(), "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc.client.generate_mass_status(lookback).await;
    let finished = get_atomic_clock_realtime().get_time_ns();
    tc.client.disconnect().await.unwrap();

    if let Some(minutes) = lookback {
        let mass = result.unwrap().unwrap();
        assert!(!mass.reports_complete());
        assert_eq!(
            mass.lookback_start(),
            Some(
                mass.ts_init
                    .saturating_sub(DurationNanos::try_from_mins(minutes).unwrap())
            )
        );
        assert_eq!(mass.order_reports().len(), 1);
        assert_eq!(
            mass.order_reports()[&VenueOrderId::from("ord-identity")].instrument_id,
            InstrumentId::from("ETH-PERP.DERIVE")
        );
        assert_eq!(mass.position_reports().len(), 1);
        assert_eq!(
            mass.position_reports()[&InstrumentId::from("ETH-PERP.DERIVE")][0].signed_decimal_qty,
            dec!(0.3)
        );
        assert_eq!(mass.fill_reports().len(), usize::from(include_valid));

        if include_valid {
            let fills = &mass.fill_reports()[&VenueOrderId::from("ord-identity")];
            assert_eq!(fills.len(), 1);
            let fill = &fills[0];
            assert_eq!(fill.account_id, AccountId::from("DERIVE-001"));
            assert_eq!(fill.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
            assert_eq!(fill.venue_order_id, VenueOrderId::from("ord-identity"));
            assert_eq!(fill.trade_id, TradeId::from("trade-valid"));
            assert_eq!(fill.client_order_id, Some(ClientOrderId::from("STRAT-O-1")));
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.last_qty.as_decimal(), dec!(1));
            assert_eq!(fill.last_px.as_decimal(), dec!(3505));
            assert_eq!(fill.commission, Money::from("0.5 USDC"));
            assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
            assert_eq!(fill.ts_event, UnixNanos::from(1_700_000_002_000_000_000));
            assert_eq!(fill.avg_px, None);
            assert_eq!(fill.venue_position_id, None);
            assert!(fill.ts_init >= mass.ts_init && fill.ts_init <= finished);
        }
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "incomplete Derive report coverage"
        );
    }

    assert_eq!(state.trade_history_calls.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_v3_fill_history_deduplicates_overlapping_pages_without_claiming_emission() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut first = sample_trade_json("trade-page-1", "order-page-1", "ETH-PERP");
    first["batch_status"] = Value::Null;
    first["tx_hash"] = Value::Null;
    first["op_uuid"] = Value::Null;
    let mut second = sample_trade_json("trade-page-2", "order-page-2", "ETH-PERP");
    second["batch_status"] = json!("ExecutingError");
    let pages = vec![
        json!({"trades": [first.clone(), first.clone()], "pagination": {"count": 2, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT}),
        json!({"trades": [first, second], "pagination": {"count": 2, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT}),
    ];
    *rest_state.trade_history_pages.lock().await = pages.clone();
    let mut tc = build_report_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let generate = || {
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETH-PERP.DERIVE")),
            None,
            Some(UnixNanos::from(1_700_000_000_000_000_000)),
            Some(UnixNanos::from(1_700_000_003_000_000_000)),
            None,
            None,
            None,
        )
    };

    let reports = tc.client.generate_fill_reports(generate()).await.unwrap();
    *rest_state.trade_history_pages.lock().await = pages;
    let retry = tc.client.generate_fill_reports(generate()).await.unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(retry.len(), 2);

    for (i, report) in reports.iter().enumerate() {
        assert_eq!(
            report.trade_id.as_str(),
            ["trade-page-1", "trade-page-2"][i]
        );
        assert_eq!(
            report.venue_order_id.as_str(),
            ["order-page-1", "order-page-2"][i]
        );
        assert_eq!(report.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
        assert_eq!(report.last_qty.as_decimal(), rust_decimal_macros::dec!(1));
        assert_eq!(report.last_px.as_decimal(), rust_decimal_macros::dec!(3505));
        assert_eq!(
            report.commission.as_decimal(),
            rust_decimal_macros::dec!(0.5)
        );
        assert_eq!(report.commission.currency, Currency::USDC());
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.ts_event, UnixNanos::from(1_700_000_002_000_000_000));
    }

    let calls = rest_state.trade_history_calls.lock().await;
    assert_eq!(calls.len(), 4);

    for (i, call) in calls.iter().enumerate() {
        assert_eq!(call["page"], json!(i % 2 + 1));
        assert_eq!(call["page_size"], json!(500));
        assert_eq!(call["from_timestamp"], json!(1_700_000_000_000_i64));
        assert_eq!(call["to_timestamp"], json!(1_700_000_003_000_i64));
        assert_eq!(call["instrument_name"], json!("ETH-PERP"));
    }

    drop(calls);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_filters_by_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.positions_response.lock().await = json!({
        "positions": [
            sample_position_json("ETH-PERP", "3"),
            sample_position_json("BTC-PERP", "-1"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_position_status_reports(&cmd)
        .await
        .expect("positions");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id.symbol.as_str(), "ETH-PERP");
    assert_eq!(reports[0].signed_decimal_qty, dec!(3));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_mass_status_timestamp_precedes_delayed_report_completion() {
    let rest_state = RestState::default();
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();

    let response = rest_state.order_history_response.lock().await;
    let clock = get_atomic_clock_realtime();
    let started = clock.get_time_ns();
    let (mass, released) = tokio::join!(tc.client.generate_mass_status(None), async {
        wait_until(
            || async { !rest_state.order_history_calls.lock().await.is_empty() },
            "history request blocked on response",
        )
        .await;
        let released = clock.get_time_ns();
        drop(response);
        released
    });
    let mass = mass.unwrap().unwrap();
    let finished = clock.get_time_ns();
    tc.client.disconnect().await.unwrap();

    assert!(started <= mass.ts_init);
    assert!(mass.ts_init < released);
    assert!(released < finished);
    assert_eq!(rest_state.order_history_calls.lock().await.len(), 1);
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn test_mass_status_preserves_sources_with_incomplete_history(#[case] request_fails: bool) {
    let rest_state = RestState::default();
    let open = order_json_with(
        "ord-live-coverage",
        "L-COVERAGE",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [open], "subaccount_id": TEST_SUBACCOUNT,
    });

    *rest_state.order_history_response.lock().await = if request_fails {
        json!({"id": 1, "error": {"code": -32602, "message": "history unavailable"}})
    } else {
        json!({"orders": [order_json_with(" ", "BAD-HISTORY", "buy", "ETH-PERP", 1_700_000_002_000, "filled")],
            "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT})
    };

    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-coverage", "ord-live-coverage", "ETH-PERP")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [sample_position_json("ETH-PERP", "0.3")], "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .unwrap()
        .unwrap();
    assert!(!mass.reports_complete());
    assert_eq!(
        mass.lookback_start(),
        Some(
            mass.ts_init
                .saturating_sub(DurationNanos::try_from_mins(10_000_000).unwrap())
        )
    );
    assert_eq!(mass.order_reports().len(), 1);
    assert_eq!(
        mass.order_reports()[&VenueOrderId::from("ord-live-coverage")].instrument_id,
        InstrumentId::from("ETH-PERP.DERIVE")
    );
    assert_eq!(mass.fill_reports().len(), 1);
    assert_eq!(
        mass.fill_reports()[&VenueOrderId::from("ord-live-coverage")][0].trade_id,
        TradeId::from("trade-coverage")
    );
    assert_eq!(mass.position_reports().len(), 1);
    assert_eq!(
        mass.position_reports()[&InstrumentId::from("ETH-PERP.DERIVE")][0].signed_decimal_qty,
        dec!(0.3)
    );
    assert_eq!(rest_state.order_history_calls.lock().await.len(), 1);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_records_salvaged_trade_coverage() {
    let rest_state = RestState::default();
    let valid = sample_trade_json("trade-good-coverage", "ord-live-coverage", "ETH-PERP");
    let mut invalid = valid.clone();
    invalid["trade_id"] = json!("trade-bad-coverage");
    invalid["direction"] = json!("short");
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [order_json_with("ord-live-coverage", "L-COVERAGE", "buy", "ETH-PERP", 1_700_000_001_000, "open")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [valid, invalid], "pagination": {"count": 2, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, WsState::default()).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .unwrap()
        .unwrap();
    assert!(!mass.reports_complete());
    assert_eq!(mass.order_reports().len(), 1);
    assert_eq!(
        mass.fill_reports()[&VenueOrderId::from("ord-live-coverage")].len(),
        1
    );
    assert_eq!(
        mass.fill_reports()[&VenueOrderId::from("ord-live-coverage")][0].trade_id,
        TradeId::from("trade-good-coverage")
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case("ord-link", "ETH-PERP", true)]
#[case("ord-orphan", "ETH-PERP", false)]
#[case("ord-link", "BTC-PERP", false)]
#[tokio::test]
async fn test_mass_status_fill_order_linkage_controls_completeness(
    #[case] fill_order_id: &str,
    #[case] fill_instrument: &str,
    #[case] complete: bool,
) {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with("ord-link", "L-LINK", "buy", "ETH-PERP", 1_700_000_002_000, "filled")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-link", fill_order_id, fill_instrument)],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.get_order_response.lock().await = json!({
        "id": 1, "error": {"code": 11006, "message": "Does not exist", "data": null},
    });
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mass.reports_complete(), complete);
    assert_eq!(mass.order_reports().len(), 1);
    assert_eq!(mass.fill_reports().len(), 1);
    let report = &mass.fill_reports()[&VenueOrderId::from(fill_order_id)][0];
    assert_eq!(report.trade_id, TradeId::from("trade-link"));
    assert_eq!(
        report.instrument_id,
        InstrumentId::from(format!("{fill_instrument}.DERIVE"))
    );
    assert_eq!(report.last_qty.as_decimal(), dec!(1));
    assert_eq!(report.last_px.as_decimal(), dec!(3505));
    assert_eq!(
        report.commission,
        Money::from_decimal(dec!(0.5), Currency::USDC()).unwrap()
    );
    assert_eq!(rest_state.get_instrument_calls.lock().await.len(), 0);
    assert_eq!(
        rest_state.get_order_calls.lock().await.len(),
        usize::from(fill_order_id == "ord-orphan")
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case("STRAT-GAP", Some(ClientOrderId::from("STRAT-GAP")))]
#[case("external-\u{03bb}", None)]
#[tokio::test]
async fn test_mass_status_recovers_order_omitted_from_history(
    #[case] label: &str,
    #[case] expected_client_order_id: Option<ClientOrderId>,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut order = order_json_with(
        "ord-gap",
        label,
        "buy",
        "ETH-PERP",
        1_700_000_002_100,
        "filled",
    );
    order["order_type"] = json!("market");
    order["time_in_force"] = json!("ioc");
    order["filled_amount"] = json!("1");
    order["average_price"] = json!("3506.2");
    rest_state
        .get_order_responses
        .lock()
        .await
        .insert("ord-gap".to_string(), order);
    let mut first = trade_json_with_label("trade-gap-first", "ord-gap", "ETH-PERP", label);
    first["trade_amount"] = json!("0.4");
    first["trade_fee"] = json!("0.3125");
    first["batch_status"] = json!("Batching");
    let mut second = trade_json_with_label("trade-gap-second", "ord-gap", "ETH-PERP", label);
    second["trade_amount"] = json!("0.6");
    second["trade_price"] = json!("3507");
    second["trade_fee"] = json!("0.875");
    second["timestamp"] = json!(1_700_000_002_100_i64);
    second["batch_status"] = json!("Batching");
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [first, second], "pagination": {"count": 2, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    let orders = mass.order_reports();
    let fills = mass.fill_reports();
    let report = &orders[&VenueOrderId::from("ord-gap")];

    assert!(mass.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(report.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(report.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
    assert_eq!(report.client_order_id, expected_client_order_id);
    assert_eq!(report.venue_order_id, VenueOrderId::from("ord-gap"));
    assert_eq!(report.order_side, Some(OrderSide::Buy));
    assert_eq!(report.order_type, OrderType::Market);
    assert_eq!(report.time_in_force, TimeInForce::Ioc);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.quantity.as_decimal(), dec!(1));
    assert_eq!(report.filled_qty.as_decimal(), dec!(1));
    assert_eq!(report.avg_px, Some(dec!(3506.2)));
    assert_eq!(
        report.ts_accepted,
        UnixNanos::from(1_700_000_000_000_000_000)
    );
    assert_eq!(report.ts_last, UnixNanos::from(1_700_000_002_100_000_000));
    assert_eq!(fills.len(), 1);
    let fills = &fills[&VenueOrderId::from("ord-gap")];
    assert_eq!(fills.len(), 2);

    for (fill, id, amount, price, fee, timestamp) in [
        (
            &fills[0],
            "trade-gap-first",
            dec!(0.4),
            dec!(3505),
            dec!(0.3125),
            1_700_000_002_000_000_000,
        ),
        (
            &fills[1],
            "trade-gap-second",
            dec!(0.6),
            dec!(3507),
            dec!(0.875),
            1_700_000_002_100_000_000,
        ),
    ] {
        assert_eq!(fill.account_id, AccountId::from("DERIVE-001"));
        assert_eq!(fill.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
        assert_eq!(fill.client_order_id, expected_client_order_id);
        assert_eq!(fill.venue_order_id, VenueOrderId::from("ord-gap"));
        assert_eq!(fill.trade_id, TradeId::from(id));
        assert_eq!(fill.order_side, OrderSide::Buy);
        assert_eq!(fill.last_qty.as_decimal(), amount);
        assert_eq!(fill.last_px.as_decimal(), price);
        assert_eq!(
            fill.commission,
            Money::from_decimal(fee, Currency::USDC()).unwrap()
        );
        assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
        assert_eq!(fill.ts_event, UnixNanos::from(timestamp));
    }

    assert_eq!(
        *rest_state.get_order_calls.lock().await,
        vec![json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "ord-gap"})],
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_unavailable_companion_remains_incomplete(
    #[values(None, Some(30), Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await = json!({
        "positions": [sample_position_json("ETH-PERP", "0.75")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("missing-first", "ord-missing", "ETH-PERP"),
                   sample_trade_json("missing-second", "ord-missing", "ETH-PERP"),
                   sample_trade_json("missing-third", "ord-missing-later", "ETH-PERP")],
        "pagination": {"count": 3, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let timestamp = get_atomic_clock_realtime().get_time_ms() as i64 - 1_000;

    for trade in state.trade_history_response.lock().await["trades"]
        .as_array_mut()
        .unwrap()
    {
        trade["timestamp"] = json!(timestamp);
    }

    *state.get_order_response.lock().await = json!({
        "id": 1, "error": {"code": 11006, "message": "Does not exist", "data": null},
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();

    if let Some(minutes) = lookback {
        let mass = result.unwrap().unwrap();
        assert!(!mass.reports_complete());
        assert_eq!(
            mass.lookback_start(),
            Some(
                mass.ts_init
                    .saturating_sub(DurationNanos::try_from_mins(minutes).unwrap())
            )
        );
        assert!(mass.order_reports().is_empty());
        assert_eq!(mass.position_reports().len(), 1);
        let positions = &mass.position_reports()[&InstrumentId::from("ETH-PERP.DERIVE")];
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].position_side, PositionSide::Long);
        assert_eq!(positions[0].signed_decimal_qty, dec!(0.75));
        assert_eq!(mass.fill_reports().len(), 2);
        let fills = &mass.fill_reports()[&VenueOrderId::from("ord-missing")];
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0].trade_id, TradeId::from("missing-first"));
        assert_eq!(fills[1].trade_id, TradeId::from("missing-second"));
        let later_fills = &mass.fill_reports()[&VenueOrderId::from("ord-missing-later")];
        assert_eq!(later_fills.len(), 1);
        assert_eq!(later_fills[0].trade_id, TradeId::from("missing-third"));
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), "incomplete Derive report coverage");
        assert!(matches!(
            error.downcast_ref::<DeriveHttpError>(),
            Some(DeriveHttpError::JsonRpc { code: 11006, .. })
        ));
    }

    let mut expected_calls =
        vec![json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "ord-missing"})];

    if lookback.is_some() {
        expected_calls
            .push(json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "ord-missing-later"}));
    }

    assert_eq!(*state.get_order_calls.lock().await, expected_calls);
    assert_eq!(
        state.order_history_calls.lock().await.len(),
        expected_calls.len() + 1
    );
}

#[rstest]
#[case::venue_order("order_id", json!("another-order"))]
#[case::instrument("instrument_name", json!("BTC-PERP"))]
#[case::side("direction", json!("sell"))]
#[case::subaccount("subaccount_id", json!(TEST_SUBACCOUNT + 1))]
#[case::upstream_error("error", json!({"code": 12345, "message": "Unavailable", "data": null}))]
#[tokio::test]
async fn test_mass_status_rejects_contradictory_companion(
    #[case] field: &str,
    #[case] value: Value,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("identity-fill", "ord-identity", "ETH-PERP")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut order = order_json_with(
        "ord-identity",
        "EXTERNAL",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "filled",
    );

    if field == "error" {
        order = json!({"id": 1, "error": value});
    } else {
        order[field] = value;
    }

    *state.get_order_response.lock().await = order;
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let error = tc.client.generate_mass_status(lookback).await.unwrap_err();
    tc.client.disconnect().await.unwrap();

    let message = error.to_string();

    match field {
        "subaccount_id" => assert!(message.contains("subaccount"), "{message}"),
        "error" => assert!(message.contains("12345"), "{message}"),
        _ => assert_eq!(message, "Native companion order identity does not match"),
    }

    assert_eq!(state.get_order_calls.lock().await.len(), 1);
}

#[rstest]
#[case::valid("label", json!("CACHED-GAP"), true)]
#[case::label("label", json!("EXTERNAL"), false)]
#[case::side("direction", json!("sell"), false)]
#[case::instrument("instrument_name", json!("BTC-PERP"), false)]
#[case::order_type("order_type", json!("market"), false)]
#[case::malformed_price("limit_price", json!("0"), false)]
#[case::unavailable("error", json!({"code": 11006, "message": "Does not exist", "data": null}), false)]
#[tokio::test]
async fn test_mass_status_companion_validates_cached_identity(
    #[case] field: &str,
    #[case] value: Value,
    #[case] valid: bool,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut order = order_json_with(
        "ord-cached-gap",
        "CACHED-GAP",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "filled",
    );
    order["filled_amount"] = json!("1");
    order[field] = value;
    let mut trade = trade_json_with_label(
        "cached-gap-fill",
        "ord-cached-gap",
        "ETH-PERP",
        "CACHED-GAP",
    );
    trade["direction"] = order["direction"].clone();
    trade["instrument_name"] = order["instrument_name"].clone();
    *state.trade_history_response.lock().await = json!({
        "trades": [trade], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.get_order_response.lock().await = order;
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let cached = accepted_order(
        build_limit_order(
            InstrumentId::from("ETH-PERP.DERIVE"),
            ClientOrderId::from("CACHED-GAP"),
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        VenueOrderId::from("ord-cached-gap"),
        AccountId::from("DERIVE-001"),
    );
    add_order_to_cache(&tc.cache, cached, Some(ClientId::from("DERIVE")));
    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();

    if valid {
        let mass = result.unwrap().unwrap();
        assert!(mass.reports_complete());
        let orders = mass.order_reports();
        let order = &orders[&VenueOrderId::from("ord-cached-gap")];
        assert_eq!(
            order.client_order_id,
            Some(ClientOrderId::from("CACHED-GAP"))
        );
        assert_eq!(order.order_side, Some(OrderSide::Buy));
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.order_status, OrderStatus::Filled);
        assert_eq!(order.quantity, Quantity::from("1.000"));
        assert_eq!(order.filled_qty, Quantity::from("1.000"));
    } else {
        let expected = match field {
            "label" | "instrument_name" => "Native companion order identity does not match",
            "direction" => "Native replacement order side does not match",
            "order_type" => "Native replacement order type does not match",
            "limit_price" => "Derive limit_price must be positive",
            "error" => "JSON-RPC error 11006: Does not exist",
            _ => unreachable!(),
        };

        assert_eq!(result.unwrap_err().to_string(), expected);
    }

    assert_eq!(state.get_order_calls.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_mass_status_normalizes_recovered_reused_labels(
    #[values(false, true)] first_in_history: bool,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    let mut orders = Vec::new();
    let mut trades = Vec::new();

    for (id, qty, price, fee, timestamp) in [
        (
            "reuse-first",
            "0.2",
            "3505",
            "0.03125",
            1_700_000_002_000_i64,
        ),
        (
            "reuse-second",
            "0.3",
            "3507",
            "0.0625",
            1_700_000_002_100_i64,
        ),
    ] {
        let mut order = order_json_with(id, "REUSED", "buy", "ETH-PERP", timestamp, "filled");
        order["amount"] = json!(qty);
        order["filled_amount"] = json!(qty);
        order["average_price"] = json!(price);
        state
            .get_order_responses
            .lock()
            .await
            .insert(id.to_string(), order.clone());
        orders.push(order);
        let mut trade = trade_json_with_label(id, id, "ETH-PERP", "REUSED");
        trade["trade_amount"] = json!(qty);
        trade["trade_price"] = json!(price);
        trade["trade_fee"] = json!(fee);
        trade["timestamp"] = json!(timestamp);
        trades.push(trade);
    }

    let history = if first_in_history {
        vec![orders.remove(0)]
    } else {
        vec![]
    };

    *state.order_history_response.lock().await = json!({
        "orders": history, "pagination": {"count": history.len(), "num_pages": usize::from(first_in_history)},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.trade_history_response.lock().await = json!({
        "trades": trades, "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let mass = tc.client.generate_mass_status(None).await.unwrap().unwrap();
    tc.client.disconnect().await.unwrap();
    let reports = mass.order_reports();
    let fills = mass.fill_reports();

    assert!(mass.reports_complete());
    assert_eq!(reports.len(), 2);
    assert_eq!(fills.len(), 2);

    for (id, qty, price, fee) in [
        ("reuse-first", dec!(0.2), dec!(3505), dec!(0.03125)),
        ("reuse-second", dec!(0.3), dec!(3507), dec!(0.0625)),
    ] {
        let order = &reports[&VenueOrderId::from(id)];
        assert_eq!(order.client_order_id, None);
        assert_eq!(order.quantity.as_decimal(), qty);
        assert_eq!(order.filled_qty.as_decimal(), qty);
        assert_eq!(order.avg_px, Some(price));
        let fill = &fills[&VenueOrderId::from(id)][0];
        assert_eq!(fill.client_order_id, None);
        assert_eq!(fill.trade_id, TradeId::from(id));
        assert_eq!(fill.last_qty.as_decimal(), qty);
        assert_eq!(fill.last_px.as_decimal(), price);
        assert_eq!(
            fill.commission,
            Money::from_decimal(fee, Currency::USDC()).unwrap()
        );
    }

    assert_eq!(
        state.get_order_calls.lock().await.len(),
        if first_in_history { 1 } else { 2 }
    );
}

#[rstest]
#[tokio::test]
async fn test_mass_status_retains_companion_outside_history_window(
    #[values(false, true)] companion_in_history: bool,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    let mut companion = order_json_with(
        "old-companion",
        "OLD-COMPANION",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "filled",
    );
    companion["filled_amount"] = json!("1");
    let unrelated = order_json_with(
        "old-unrelated",
        "OLD-UNRELATED",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "cancelled",
    );
    let mut orders = vec![unrelated];
    if companion_in_history {
        orders.push(companion.clone());
    }

    *state.get_order_response.lock().await = companion;
    *state.order_history_response.lock().await = json!({
        "orders": orders, "pagination": {"count": orders.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut trade =
        trade_json_with_label("recent-fill", "old-companion", "ETH-PERP", "OLD-COMPANION");
    trade["timestamp"] = json!(get_atomic_clock_realtime().get_time_ms());
    *state.trade_history_response.lock().await = json!({
        "trades": [trade], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(Some(1))
        .await
        .unwrap()
        .unwrap();
    tc.client.disconnect().await.unwrap();
    let reports = mass.order_reports();
    let fills = mass.fill_reports();

    assert!(mass.reports_complete());
    assert_eq!(reports.len(), 1);
    let report = &reports[&VenueOrderId::from("old-companion")];
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("OLD-COMPANION"))
    );
    assert_eq!(report.ts_last, UnixNanos::from(1_700_000_002_000_000_000));
    assert_eq!(report.filled_qty.as_decimal(), dec!(1));
    assert_eq!(fills.len(), 1);
    assert_eq!(
        fills[&VenueOrderId::from("old-companion")][0].trade_id,
        TradeId::from("recent-fill")
    );
    assert_eq!(
        state.get_order_calls.lock().await.len(),
        usize::from(!companion_in_history)
    );
}

#[rstest]
#[tokio::test]
async fn test_mass_status_history_processing_obeys_bounded_source_policy(
    #[values("open", "filled")] status: &str,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await = json!({
        "orders": [order_json_with("valid-open", "VALID-OPEN", "buy", "ETH-PERP", 1_700_000_002_000, "open")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.trade_history_response.lock().await = json!({
        "trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": [order_json_with("missing-metadata", "MISSING-METADATA", "buy", "UNLOADED-PERP", 1_700_000_001_000, status)],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();

    if status == "filled" {
        let mass = result.unwrap().unwrap();
        assert_eq!(mass.reports_complete(), lookback.is_none());
        assert_eq!(mass.order_reports().len(), 2);
        assert_eq!(
            mass.order_reports()[&VenueOrderId::from("missing-metadata")].order_status,
            OrderStatus::Filled
        );
        let report = &mass.order_reports()[&VenueOrderId::from("valid-open")];
        assert_eq!(report.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("VALID-OPEN"))
        );
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.quantity.as_decimal(), dec!(1));
        assert!(mass.fill_reports().is_empty());
        assert_eq!(mass.position_reports().len(), 1);
        assert_eq!(
            mass.position_reports()[&InstrumentId::from("ETH-PERP.DERIVE")][0].signed_decimal_qty,
            dec!(0)
        );
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "missing Derive instrument metadata for UNLOADED-PERP.DERIVE"
        );
    }

    assert!(state.get_order_calls.lock().await.is_empty());
}

#[rstest]
#[case::side("direction", json!("sell"))]
#[case::instrument("instrument_name", json!("BTC-PERP"))]
#[tokio::test]
async fn test_mass_status_rejects_contradictory_later_companion_fill(
    #[case] field: &str,
    #[case] value: Value,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut order = order_json_with(
        "multi-fill",
        "MULTI-FILL",
        "buy",
        "ETH-PERP",
        1_700_000_002_100,
        "filled",
    );
    order["filled_amount"] = json!("1");
    *state.get_order_response.lock().await = order;
    let mut first = trade_json_with_label("first-fill", "multi-fill", "ETH-PERP", "MULTI-FILL");
    first["trade_amount"] = json!("0.4");
    let mut second = trade_json_with_label("second-fill", "multi-fill", "ETH-PERP", "MULTI-FILL");
    second["trade_amount"] = json!("0.6");
    second["timestamp"] = json!(1_700_000_002_100_i64);
    second[field] = value;
    *state.trade_history_response.lock().await = json!({
        "trades": [first, second], "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let error = tc.client.generate_mass_status(lookback).await.unwrap_err();
    tc.client.disconnect().await.unwrap();

    assert_eq!(
        error.to_string(),
        "Native companion order identity does not match"
    );
    assert_eq!(
        *state.get_order_calls.lock().await,
        vec![json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "multi-fill"})]
    );
}

#[rstest]
#[tokio::test]
async fn test_mass_status_recovered_label_considers_open_order_ancestry(
    #[values(false, true)] linear_chain: bool,
) {
    let state = RestState::default();
    let mut open = order_json_with(
        "open-current",
        "SHARED-LABEL",
        "buy",
        "ETH-PERP",
        1_700_000_003_000,
        "open",
    );
    open["creation_timestamp"] = json!(1_700_000_002_500_i64);
    if linear_chain {
        open["replaced_order_id"] = json!("recovered-filled");
    }

    open["filled_amount"] = json!("0.2");
    *state.open_orders_response.lock().await =
        json!({"orders": [open], "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({
        "orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut closed = order_json_with(
        "recovered-filled",
        "SHARED-LABEL",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "filled",
    );
    closed["amount"] = json!("0.1");
    closed["filled_amount"] = json!("0.1");
    *state.get_order_response.lock().await = closed;
    let mut trade = trade_json_with_label(
        "shared-label-fill",
        "recovered-filled",
        "ETH-PERP",
        "SHARED-LABEL",
    );
    trade["trade_amount"] = json!("0.1");
    let mut open_trade = trade_json_with_label(
        "open-label-fill",
        "open-current",
        "ETH-PERP",
        "SHARED-LABEL",
    );
    open_trade["trade_amount"] = json!("0.2");
    open_trade["trade_price"] = json!("3506");
    open_trade["trade_fee"] = json!("0.125");
    open_trade["timestamp"] = json!(1_700_000_003_000_i64);
    *state.trade_history_response.lock().await = json!({
        "trades": [trade, open_trade], "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let mass = tc.client.generate_mass_status(None).await.unwrap().unwrap();
    tc.client.disconnect().await.unwrap();
    let expected_cid = linear_chain.then_some(ClientOrderId::from("SHARED-LABEL"));
    let orders = mass.order_reports();
    let fills = mass.fill_reports();

    assert!(mass.reports_complete());
    assert_eq!(orders.len(), 2);
    let open = &orders[&VenueOrderId::from("open-current")];
    assert_eq!(
        open.client_order_id,
        Some(ClientOrderId::from("SHARED-LABEL"))
    );
    assert_eq!(open.order_status, OrderStatus::PartiallyFilled);
    assert_eq!(
        open.quantity.as_decimal(),
        if linear_chain { dec!(1.1) } else { dec!(1) }
    );
    assert_eq!(
        open.filled_qty.as_decimal(),
        if linear_chain { dec!(0.3) } else { dec!(0.2) }
    );
    let closed = &orders[&VenueOrderId::from("recovered-filled")];
    assert_eq!(closed.client_order_id, expected_cid);
    assert_eq!(closed.order_status, OrderStatus::Filled);
    assert_eq!(closed.filled_qty.as_decimal(), dec!(0.1));
    assert_eq!(fills.len(), 2);
    let fill = &fills[&VenueOrderId::from("recovered-filled")][0];
    assert_eq!(fill.client_order_id, expected_cid);
    assert_eq!(fill.trade_id, TradeId::from("shared-label-fill"));
    assert_eq!(fill.last_qty.as_decimal(), dec!(0.1));
    assert_eq!(fill.last_px.as_decimal(), dec!(3505));
    assert_eq!(fill.commission, Money::from("0.5 USDC"));
    let open_fill = &fills[&VenueOrderId::from("open-current")][0];
    assert_eq!(
        open_fill.client_order_id,
        Some(ClientOrderId::from("SHARED-LABEL"))
    );
    assert_eq!(open_fill.trade_id, TradeId::from("open-label-fill"));
    assert_eq!(open_fill.last_qty.as_decimal(), dec!(0.2));
    assert_eq!(open_fill.last_px.as_decimal(), dec!(3506));
    assert_eq!(open_fill.commission, Money::from("0.125 USDC"));
    assert_eq!(state.get_order_calls.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_mass_status_never_infers_flat_for_spot() {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.positions_response.lock().await =
        json!({"positions": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with("ord-spot-coverage", "L-SPOT", "buy", "ETH-USDC", 1_700_000_002_000, "filled")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-spot-coverage", "ord-spot-coverage", "ETH-USDC")],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, WsState::default()).await;
    let definition =
        serde_json::from_str(include_str!("../../test_data/spot/instrument_eth.json")).unwrap();
    tc.client.cache_instrument(definition).unwrap();
    tc.client.connect().await.unwrap();
    let mass = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .unwrap()
        .unwrap();
    assert!(mass.reports_complete());
    assert_eq!(mass.order_reports().len(), 1);
    assert_eq!(
        mass.fill_reports()[&VenueOrderId::from("ord-spot-coverage")][0].trade_id,
        TradeId::from("trade-spot-coverage")
    );
    assert_eq!(mass.position_reports().len(), 0);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_builds_startup_snapshot_from_http_reports() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [order_json_with(
            "ord-open-1", "L-OPEN", "buy", "ETH-PERP", 1_700_000_001_000, "open",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with(
            "ord-filled-1", "L-FILLED", "sell", "ETH-PERP", 1_700_000_002_000, "filled",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-fill-1", "ord-filled-1", "ETH-PERP")],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [sample_position_json("ETH-PERP", "0.3")],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let mass_status = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .expect("mass status request succeeds")
        .expect("Derive returns mass status");

    let order_reports = mass_status.order_reports();
    let fill_reports = mass_status.fill_reports();
    let position_reports = mass_status.position_reports();
    let eth_position_reports = position_reports
        .get(&InstrumentId::from("ETH-PERP.DERIVE"))
        .expect("ETH-PERP position report");

    assert_eq!(mass_status.client_id, ClientId::from("DERIVE"));
    assert_eq!(mass_status.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(mass_status.venue, *DERIVE_VENUE);
    assert_eq!(
        mass_status.lookback_start(),
        Some(
            mass_status
                .ts_init
                .saturating_sub(DurationNanos::try_from_mins(10_000_000).unwrap())
        ),
    );
    assert!(mass_status.reports_complete());
    assert_eq!(order_reports.len(), 2);
    assert!(order_reports.contains_key(&VenueOrderId::from("ord-open-1")));
    assert!(order_reports.contains_key(&VenueOrderId::from("ord-filled-1")));
    assert_eq!(fill_reports.len(), 1);
    assert!(fill_reports.contains_key(&VenueOrderId::from("ord-filled-1")));
    assert_eq!(eth_position_reports.len(), 1);
    assert_eq!(eth_position_reports[0].signed_decimal_qty, dec!(0.3));

    let open_order_calls = rest_state.open_orders_calls.lock().await;
    let order_history_calls = rest_state.order_history_calls.lock().await;
    let trade_history_calls = rest_state.trade_history_calls.lock().await;
    let position_calls = rest_state.positions_calls.lock().await;

    assert_eq!(open_order_calls.len(), 1);
    assert_eq!(order_history_calls.len(), 1);
    assert_eq!(trade_history_calls.len(), 1);
    assert_eq!(position_calls.len(), 1);
    assert!(open_order_calls[0].get("from_timestamp").is_none());
    assert!(
        order_history_calls[0]
            .get("from_timestamp")
            .and_then(Value::as_i64)
            .is_some()
    );
    assert!(
        trade_history_calls[0]
            .get("from_timestamp")
            .and_then(Value::as_i64)
            .is_some()
    );
    assert!(position_calls[0].get("from_timestamp").is_none());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(" ")]
#[case("external-\u{03bb}")]
#[tokio::test]
async fn test_generate_mass_status_preserves_external_unrepresentable_labels(#[case] label: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [
            order_json_with("ord-external-1", label, "buy", "ETH-PERP", 1_700_000_001_000, "filled"),
            order_json_with("ord-external-2", label, "sell", "ETH-PERP", 1_700_000_002_000, "cancelled"),
        ],
        "pagination": {"count": 2, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [trade_json_with_label("trade-external-1", "ord-external-1", "ETH-PERP", label)],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let mass_status = tc
        .client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("mass status report");
    let orders = mass_status.order_reports();
    let fills = mass_status.fill_reports();
    let filled = orders.get(&VenueOrderId::from("ord-external-1")).unwrap();
    let cancelled = orders.get(&VenueOrderId::from("ord-external-2")).unwrap();
    let fill = &fills[&VenueOrderId::from("ord-external-1")][0];

    assert_eq!(orders.len(), 2);
    assert_eq!(filled.client_order_id, None);
    assert_eq!(filled.order_status, OrderStatus::Filled);
    assert_eq!(cancelled.client_order_id, None);
    assert_eq!(cancelled.order_status, OrderStatus::Canceled);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&VenueOrderId::from("ord-external-1")].len(), 1);
    assert_eq!(fill.client_order_id, None);
    assert_eq!(fill.trade_id, TradeId::from("trade-external-1"));
    assert_eq!(fill.last_qty.as_decimal(), dec!(1));
    assert_eq!(fill.last_px.as_decimal(), dec!(3505));
    assert_eq!(fill.commission.as_decimal(), dec!(0.5));
    assert_eq!(fill.commission.currency, Currency::USDC());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_normalizes_duplicate_labels() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let old_order = order_json_with(
        "ord-replace-old",
        "L-REPLACE",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "cancelled",
    );
    let mut replacement_order = order_json_with(
        "ord-replace-new",
        "L-REPLACE",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    replacement_order["replaced_order_id"] = json!("ord-replace-old");
    let reused_order_1 = order_json_with(
        "ord-reused-1",
        "L-REUSED",
        "sell",
        "ETH-PERP",
        1_700_000_003_000,
        "filled",
    );
    let reused_order_2 = order_json_with(
        "ord-reused-2",
        "L-REUSED",
        "sell",
        "ETH-PERP",
        1_700_000_004_000,
        "cancelled",
    );
    let mixed_old_order = order_json_with(
        "ord-mixed-old",
        "L-MIXED",
        "buy",
        "ETH-PERP",
        1_700_000_005_000,
        "cancelled",
    );
    let mut mixed_replacement_order = order_json_with(
        "ord-mixed-new",
        "L-MIXED",
        "buy",
        "ETH-PERP",
        1_700_000_006_000,
        "filled",
    );
    mixed_replacement_order["replaced_order_id"] = json!("ord-mixed-old");
    let mixed_unrelated_order = order_json_with(
        "ord-mixed-unrelated",
        "L-MIXED",
        "sell",
        "ETH-PERP",
        1_700_000_007_000,
        "cancelled",
    );
    let active_history_order = order_json_with(
        "ord-active",
        "L-ACTIVE",
        "buy",
        "ETH-PERP",
        1_700_000_008_000,
        "open",
    );
    let active_label_reuse = order_json_with(
        "ord-active-reuse",
        "L-ACTIVE",
        "sell",
        "ETH-PERP",
        1_700_000_009_000,
        "filled",
    );
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [active_history_order.clone()],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [
            old_order,
            replacement_order,
            reused_order_1,
            reused_order_2,
            mixed_old_order,
            mixed_replacement_order,
            mixed_unrelated_order,
            active_history_order,
            active_label_reuse,
        ],
        "pagination": {"count": 9, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [trade_json_with_label(
            "trade-reused-1",
            "ord-reused-1",
            "ETH-PERP",
            "L-REUSED",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let history_cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
    );

    let history_reports = tc
        .client
        .generate_order_status_reports(&history_cmd)
        .await
        .expect("history reports");
    assert_eq!(history_reports.len(), 9);

    for report in &history_reports {
        let expected = match report.venue_order_id.as_str() {
            "ord-replace-old" | "ord-replace-new" => ClientOrderId::from("L-REPLACE"),
            "ord-reused-1" | "ord-reused-2" => ClientOrderId::from("L-REUSED"),
            "ord-mixed-old" | "ord-mixed-new" | "ord-mixed-unrelated" => {
                ClientOrderId::from("L-MIXED")
            }
            "ord-active" | "ord-active-reuse" => ClientOrderId::from("L-ACTIVE"),
            venue_order_id => panic!("unexpected venue order ID {venue_order_id}"),
        };

        assert_eq!(report.client_order_id, Some(expected));
    }

    let mass_status = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .expect("mass status request succeeds")
        .expect("Derive returns mass status");
    let reports = mass_status.order_reports();
    let old_report = reports
        .get(&VenueOrderId::from("ord-replace-old"))
        .expect("superseded order report");
    let replacement_report = reports
        .get(&VenueOrderId::from("ord-replace-new"))
        .expect("replacement order report");

    assert_eq!(
        old_report.client_order_id,
        Some(ClientOrderId::from("L-REPLACE")),
    );
    assert_eq!(
        replacement_report.client_order_id,
        Some(ClientOrderId::from("L-REPLACE")),
    );

    for venue_order_id in ["ord-reused-1", "ord-reused-2"] {
        let report = reports
            .get(&VenueOrderId::from(venue_order_id))
            .expect("reused-label order report");
        assert!(report.client_order_id.is_none());
    }

    for venue_order_id in ["ord-mixed-old", "ord-mixed-new", "ord-mixed-unrelated"] {
        let report = reports
            .get(&VenueOrderId::from(venue_order_id))
            .expect("mixed-label order report");
        assert!(report.client_order_id.is_none());
    }

    assert_eq!(
        reports
            .get(&VenueOrderId::from("ord-active"))
            .expect("open order report")
            .client_order_id,
        Some(ClientOrderId::from("L-ACTIVE")),
    );
    assert!(
        reports
            .get(&VenueOrderId::from("ord-active-reuse"))
            .expect("reused active-label order report")
            .client_order_id
            .is_none(),
    );
    let fills = mass_status.fill_reports();
    let reused_fills = fills
        .get(&VenueOrderId::from("ord-reused-1"))
        .expect("reused-label fill reports");
    assert_eq!(reused_fills.len(), 1);
    assert_eq!(reused_fills[0].trade_id, TradeId::from("trade-reused-1"));
    assert!(reused_fills[0].client_order_id.is_none());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::perp("ETH-PERP", dec!(2553.01), dec!(2553.87589666777), dec!(0.086589666777), dec!(2552.59), dec!(0.08658522))]
#[case::option("ETH-20261106-2225-C", dec!(98.8), dec!(104.48782069511), dec!(0.56878207), dec!(98.4), dec!(0.5))]
#[tokio::test]
async fn test_mass_status_fee_inclusive_average_keeps_real_fills(
    #[case] symbol: &str,
    #[case] entry_px: Decimal,
    #[case] venue_average: Decimal,
    #[case] opening_fee: Decimal,
    #[case] close_px: Decimal,
    #[case] closing_fee: Decimal,
    #[values(false, true)] prior_closed_lifecycle: bool,
) {
    let state = RestState::default();
    let cid = ClientOrderId::from("FEE-AVERAGE-ENTRY");
    let instrument_id = InstrumentId::from(format!("{symbol}.DERIVE"));

    let quantity = if symbol == "ETH-PERP" {
        Quantity::from("0.100")
    } else {
        Quantity::from("0.10")
    };

    let entry_price = Price::from(entry_px.to_string());
    let close_price = Price::from(close_px.to_string());
    let opening_commission = Money::from_decimal(opening_fee, Currency::USDC()).unwrap();
    let closing_commission = Money::from_decimal(closing_fee, Currency::USDC()).unwrap();
    let total_commission = opening_commission + closing_commission;
    let venue_order_id = VenueOrderId::from("fee-average-entry");
    let trade_id = TradeId::from("fee-average-fill");
    let mut order = order_json_with(
        venue_order_id.as_str(),
        cid.as_str(),
        "buy",
        symbol,
        1_700_000_002_000,
        "filled",
    );
    order["amount"] = json!("0.1");
    order["filled_amount"] = json!("0.1");
    order["average_price"] = json!(entry_px.to_string());
    order["limit_price"] = json!(entry_px.to_string());
    order["order_fee"] = json!(opening_fee.to_string());
    let mut trade = trade_json_with_label(
        trade_id.as_str(),
        venue_order_id.as_str(),
        symbol,
        cid.as_str(),
    );
    trade["trade_amount"] = json!("0.1");
    trade["trade_price"] = json!(entry_px.to_string());
    trade["trade_fee"] = order["order_fee"].clone();
    let mut position = sample_position_json(symbol, "0.1");
    position["average_price"] = json!(venue_average.to_string());
    if symbol != "ETH-PERP" {
        position["instrument_type"] = json!("option");
    }

    position["average_price_excl_fees"] = trade["trade_price"].clone();
    position["total_fees"] = trade["trade_fee"].clone();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    let mut orders = Vec::new();
    let mut trades = Vec::new();

    if prior_closed_lifecycle {
        for (label, direction, price, fee, timestamp) in [
            (
                "PREVIOUS-ENTRY",
                "buy",
                "2500.00",
                "0.01",
                1_700_000_000_000,
            ),
            (
                "PREVIOUS-CLOSE",
                "sell",
                "2501.00",
                "0.02",
                1_700_000_001_000,
            ),
        ] {
            let mut previous =
                order_json_with(label, label, direction, symbol, timestamp, "filled");
            previous["amount"] = json!("0.2");
            previous["filled_amount"] = json!("0.2");
            previous["average_price"] = json!(price);
            previous["limit_price"] = json!(price);
            previous["order_fee"] = json!(fee);
            orders.push(previous);
            let mut previous = trade_json_with_label(label, label, symbol, label);
            previous["direction"] = json!(direction);
            previous["trade_amount"] = json!("0.2");
            previous["trade_price"] = json!(price);
            previous["trade_fee"] = json!(fee);
            previous["timestamp"] = json!(timestamp);
            trades.push(previous);
        }
    }

    orders.push(order);
    trades.push(trade);
    *state.order_history_response.lock().await = json!({"orders": orders, "pagination": {"count": orders.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    *state.trade_history_response.lock().await = json!({"trades": trades, "pagination": {"count": trades.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await =
        json!({"positions": [position], "subaccount_id": TEST_SUBACCOUNT});
    let mut tc = build_report_client(state, WsState::default()).await;

    if symbol != "ETH-PERP" {
        let mut definition = option_instrument_json(symbol, "C", "2225");
        definition["tick_size"] = json!("0.1");
        let raw: DeriveInstrument = serde_json::from_value(definition).unwrap();
        let instrument = parse_derive_instrument_any(&raw, UnixNanos::default())
            .unwrap()
            .unwrap();
        tc.client.cache_instrument(raw).unwrap();
        tc.cache.borrow_mut().add_instrument(instrument).unwrap();
    }

    tc.client.connect().await.unwrap();
    let mass = tc.client.generate_mass_status(None).await.unwrap().unwrap();
    tc.client.disconnect().await.unwrap();
    assert!(
        tc.cache
            .borrow()
            .orders(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        tc.cache
            .borrow()
            .positions(None, None, None, None, None)
            .is_empty()
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), tc.cache.clone(), None);
    engine.register_client(Box::new(tc.client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, tc.cache.clone(), ExecutionManagerConfig::default()).unwrap();

    for pass in 0..2 {
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert_eq!(result.unresolved_positions, Vec::<String>::new());
        let cache = tc.cache.borrow();
        let order = cache.order(&cid).unwrap();

        let fills: Vec<_> = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        let positions = cache.positions_open(
            None,
            Some(&instrument_id),
            None,
            Some(&AccountId::from("DERIVE-001")),
            None,
        );

        assert_eq!(
            mass.position_reports()[&instrument_id][0].avg_px_open,
            Some(venue_average)
        );
        assert_eq!(
            cache.orders(None, None, None, None, None).len(),
            if prior_closed_lifecycle && pass == 1 {
                3
            } else {
                1
            }
        );
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.filled_qty(), quantity);
        assert_eq!(order.avg_px(), Some(entry_px));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].venue_order_id, venue_order_id);
        assert_eq!(fills[0].trade_id, trade_id);
        assert_eq!(fills[0].order_side, OrderSide::Buy);
        assert_eq!(fills[0].last_qty, quantity);
        assert_eq!(fills[0].last_px, entry_price);
        assert_eq!(fills[0].commission, Some(opening_commission));
        assert_eq!(
            fills[0].ts_event,
            UnixNanos::from(1_700_000_002_000_000_000_u64)
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].instrument_id, instrument_id);
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(positions[0].quantity, quantity);
        assert_eq!(positions[0].signed_decimal_qty(), dec!(0.1));
        assert_eq!(positions[0].avg_px_open, entry_px);
        assert_eq!(
            positions[0].trade_ids.iter().copied().collect::<Vec<_>>(),
            vec![trade_id]
        );
        assert_eq!(positions[0].commissions(), vec![opening_commission]);
        assert_eq!(positions[0].realized_pnl, Some(-opening_commission));
        assert_eq!(
            positions[0].unrealized_pnl(entry_price).unwrap(),
            Money::from("0.00000000 USDC")
        );
    }

    let close_cid = ClientOrderId::from("FEE-AVERAGE-CLOSE");
    let close_order_id = VenueOrderId::from("fee-average-close");
    let close_trade_id = TradeId::from("fee-average-close-fill");
    let close_ts = UnixNanos::from(1_700_000_003_000_000_000_u64);
    let mut close_order = mass.order_reports()[&venue_order_id].clone();
    close_order.client_order_id = Some(close_cid);
    close_order.venue_order_id = close_order_id;
    close_order.order_side = Some(OrderSide::Sell);
    close_order.price = Some(close_price);
    close_order.avg_px = Some(close_px);
    close_order.ts_accepted = close_ts;
    close_order.ts_last = close_ts;
    let mut close_fill = mass.fill_reports()[&venue_order_id][0].clone();
    close_fill.client_order_id = Some(close_cid);
    close_fill.venue_order_id = close_order_id;
    close_fill.trade_id = close_trade_id;
    close_fill.order_side = OrderSide::Sell;
    close_fill.last_px = close_price;
    close_fill.commission = closing_commission;
    close_fill.ts_event = close_ts;

    let flat = PositionStatusReport::new(
        mass.account_id,
        instrument_id,
        PositionSide::Flat,
        Quantity::from("0.000"),
        close_ts,
        close_ts,
        None,
        None,
        None,
    );

    let mut closed_mass =
        ExecutionMassStatus::new(mass.client_id, mass.account_id, mass.venue, close_ts, None);
    closed_mass.add_order_reports(vec![close_order]);
    closed_mass.add_fill_reports(vec![close_fill]);
    closed_mass.add_position_reports(vec![flat]);
    for _ in 0..2 {
        let result = manager.reconcile_execution_mass_status(&closed_mass, &engine);
        let cache = tc.cache.borrow();
        let positions = cache.positions(
            None,
            Some(&instrument_id),
            None,
            Some(&mass.account_id),
            None,
        );
        let close_order = cache.order(&close_cid).unwrap();

        let fills: Vec<_> = close_order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(result.unresolved_positions, Vec::<String>::new());
        assert_eq!(
            cache.orders(None, None, None, None, None).len(),
            if prior_closed_lifecycle { 4 } else { 2 }
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.000"));
        assert_eq!(positions[0].avg_px_open, entry_px);
        assert_eq!(positions[0].avg_px_close, Some(close_px));
        assert_eq!(
            positions[0].trade_ids,
            [trade_id, close_trade_id].into_iter().collect()
        );
        assert_eq!(positions[0].commissions(), vec![total_commission]);
        assert_eq!(
            positions[0].realized_pnl,
            Some(
                Money::from_decimal((close_px - entry_px) * dec!(0.1), Currency::USDC()).unwrap()
                    - total_commission
            )
        );
        assert_eq!(close_order.filled_qty(), quantity);
        assert_eq!(close_order.avg_px(), Some(close_px));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_px, close_price);
        assert_eq!(fills[0].last_qty, quantity);
        assert_eq!(fills[0].commission, Some(closing_commission));
        assert_eq!(fills[0].trade_id, close_trade_id);
        assert_eq!(fills[0].venue_order_id, close_order_id);
        assert_eq!(fills[0].ts_event, close_ts);
    }
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_adds_flat_position_without_current_position() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with(
            "ord-filled-flat", "L-FILLED-FLAT", "buy", "ETH-PERP", 1_700_000_002_000, "filled",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-flat-1", "ord-filled-flat", "ETH-PERP")],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let mass_status = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .expect("mass status request succeeds")
        .expect("Derive returns mass status");

    let position_reports = mass_status.position_reports();
    let eth_reports = position_reports
        .get(&InstrumentId::from("ETH-PERP.DERIVE"))
        .expect("ETH-PERP flat position report");

    assert_eq!(eth_reports.len(), 1);
    assert_eq!(eth_reports[0].position_side, PositionSide::Flat);
    assert_eq!(eth_reports[0].signed_decimal_qty, dec!(0));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("0.1234567890123456789012345678912345")]
#[case("0.0001")]
#[tokio::test]
async fn test_generate_mass_status_rejects_unrepresentable_position(#[case] amount: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [
            order_json_with(
                "ord-held-eth", "L-HELD-ETH", "buy", "ETH-PERP", 1_700_000_003_000, "filled",
            ),
            order_json_with(
                "ord-flat-btc", "L-FLAT-BTC", "sell", "BTC-PERP", 1_700_000_004_000, "filled",
            ),
        ],
        "pagination": {"count": 2, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [],
        "pagination": {"count": 0, "num_pages": 0},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [
            sample_position_json("ETH-PERP", amount),
            sample_position_json("SOL-PERP", "2.5"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.expect("connect succeeds");

    let err = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .unwrap_err();

    assert!(format!("{err:#}").contains("cannot be represented exactly"));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_without_lookback_omits_time_window() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [],
        "pagination": {"count": 0, "num_pages": 0},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [],
        "pagination": {"count": 0, "num_pages": 0},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.positions_response.lock().await = json!({
        "positions": [],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let mass_status = tc
        .client
        .generate_mass_status(None)
        .await
        .expect("mass status request succeeds")
        .expect("Derive returns mass status");

    let open_order_calls = rest_state.open_orders_calls.lock().await;
    let order_history_calls = rest_state.order_history_calls.lock().await;
    let trade_history_calls = rest_state.trade_history_calls.lock().await;
    let position_calls = rest_state.positions_calls.lock().await;

    assert!(mass_status.order_reports().is_empty());
    assert!(mass_status.fill_reports().is_empty());
    assert!(mass_status.position_reports().is_empty());
    assert_eq!(open_order_calls.len(), 1);
    assert_eq!(order_history_calls.len(), 1);
    assert_eq!(trade_history_calls.len(), 1);
    assert_eq!(position_calls.len(), 1);
    assert!(open_order_calls[0].get("from_timestamp").is_none());
    assert!(order_history_calls[0].get("from_timestamp").is_none());
    assert!(trade_history_calls[0].get("from_timestamp").is_none());
    assert!(position_calls[0].get("from_timestamp").is_none());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_rejects_conflicting_native_order_identity() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [order_json_with(
            "ord-overlap-1", "L-OPEN", "buy", "ETH-PERP", 1_700_000_003_000, "open",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    *rest_state.order_history_response.lock().await = json!({
        "orders": [order_json_with(
            "ord-overlap-1", "L-HISTORY", "buy", "ETH-PERP", 1_700_000_002_000, "filled",
        )],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let result = tc.client.generate_mass_status(Some(10_000_000)).await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "Conflicting Derive order identity for ord-overlap-1",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_by_venue_id_uses_get_order() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        Some(VenueOrderId::from("ord-mock-1")),
        None,
        None,
        None,
    );

    let report = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .expect("report")
        .expect("some");
    assert_eq!(report.venue_order_id.as_str(), "ord-mock-1");
    let calls = rest_state.get_order_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["order_id"].as_str(), Some("ord-mock-1"));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(" ")]
#[case("external-\u{03bb}")]
#[tokio::test]
async fn test_generate_order_status_report_invalid_id_returns_error(#[case] invalid_id: &str) {
    let rest_state = RestState::default();
    *rest_state.get_order_response.lock().await = order_json_with(
        invalid_id,
        "STRAT-QUERY",
        "sell",
        "ETH-PERP",
        1_700_000_003_000,
        "open",
    );
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.expect("connect");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(ClientOrderId::from("STRAT-QUERY")),
        Some(VenueOrderId::from("ord-query-known")),
        None,
        None,
        None,
    );

    let error = tc.client.generate_order_status_report(&cmd).await.expect_err(
        "invalid returned venue identity must leave targeted coverage incomplete, not report absence",
    );
    assert_eq!(error.to_string(), "invalid Derive order_id");
    assert_eq!(
        *rest_state.get_order_calls.lock().await,
        vec![json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "ord-query-known"})],
    );
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);
    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(" ")]
#[case("external-\u{03bb}")]
#[tokio::test]
async fn test_generate_order_status_report_invalid_label_uses_command_id(#[case] label: &str) {
    let rest_state = RestState::default();
    let mut order = order_json_with(
        "ord-query-valid",
        label,
        "sell",
        "ETH-PERP",
        1_700_000_003_000,
        "filled",
    );
    order["amount"] = json!("1.25");
    order["filled_amount"] = json!("1.25");
    *rest_state.get_order_response.lock().await = order;
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.expect("connect");
    let client_order_id = ClientOrderId::from("STRAT-QUERY-FALLBACK");
    let venue_order_id = VenueOrderId::from("ord-query-valid");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        Some(client_order_id),
        Some(venue_order_id),
        None,
        None,
        None,
    );

    let report = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .expect("report")
        .expect("some");
    let mut expected = OrderStatusReport::new(
        AccountId::from("DERIVE-001"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        venue_order_id,
        Some(OrderSide::Sell),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1.25"),
        Quantity::from("1.25"),
        UnixNanos::from(1_700_000_000_000_000_000),
        UnixNanos::from(1_700_000_003_000_000_000),
        report.ts_init,
        Some(report.report_id),
    )
    .with_client_order_id(client_order_id)
    .with_price(Price::from("3500"));
    expected.avg_px = Some(dec!(3500));
    assert_eq!(report, expected);
    assert_eq!(
        *rest_state.get_order_calls.lock().await,
        vec![json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "ord-query-valid"})],
    );
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);
    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_by_venue_id_falls_back_to_trigger_orders() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_order_response.lock().await = json!({
        "jsonrpc": "2.0",
        "error": {"code": -32602, "message": "Order not found"},
    });

    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");
    *rest_state.trigger_orders_response.lock().await = json!({
        "orders": [trigger_order_json_with(
            "trig-venue-1",
            "STRAT-TRIG-VENUE",
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "market",
            "untriggered",
            "3417",
            "3400",
            "mark",
            "stoploss",
        )],
        "subaccount_id": TEST_SUBACCOUNT,
    });

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        Some(VenueOrderId::from("trig-venue-1")),
        None,
        None,
        None,
    );

    let report = tc
        .client
        .generate_order_status_report(&cmd)
        .await
        .expect("report")
        .expect("some");
    assert_eq!(report.venue_order_id.as_str(), "trig-venue-1");
    assert_eq!(report.order_type, OrderType::StopMarket);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("STRAT-TRIG-VENUE"))
    );
    assert_eq!(rest_state.get_order_calls.lock().await.len(), 1);
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 3);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_orders_notification_emits_order_status_report() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    // Wait for the connect-time subscribe to land before pushing a
    // notification so the order of operations matches the live venue.
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    // Drain the initial account-state event emitted at connect.
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let data = json!([sample_order_json()]);
    let frame = make_subscription_frame(&channel, &data);
    ws_state.push_notification(frame);

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(ExecutionReport::Order(_))),
        "OrderStatusReport from WS",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event {
        assert_eq!(report.venue_order_id.as_str(), "ord-mock-1");
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_trades_notification_emits_fill_report() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.trades");
    let data = json!([sample_trade_json("trade-ws-1", "ord-ws-1", "ETH-PERP")]);
    let frame = make_subscription_frame(&channel, &data);
    ws_state.push_notification(frame);

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(ExecutionReport::Fill(_))),
        "FillReport from WS",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event {
        assert_eq!(report.trade_id.as_str(), "trade-ws-1");
        assert_eq!(report.venue_order_id.as_str(), "ord-ws-1");
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_trades_dedup_suppresses_repeated_trade_id() {
    // The same trade arriving twice on the WS .trades channel (typical
    // immediately after a reconnect replay) must emit only one FillReport.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.trades");
    let data = json!([sample_trade_json("trade-dup-1", "ord-dup-1", "ETH-PERP")]);
    let mut early = data.clone();
    early[0]["batch_status"] = Value::Null;
    early[0]["tx_hash"] = Value::Null;
    early[0]["op_uuid"] = Value::Null;
    let mut later = data.clone();
    later[0]["batch_status"] = json!("SettlingError");
    ws_state.push_notification(make_subscription_frame(&channel, &early));
    ws_state.push_notification(make_subscription_frame(&channel, &later));

    let first = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(ExecutionReport::Fill(_))),
        "first FillReport from WS",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Fill(report)) = first {
        assert_eq!(report.trade_id.as_str(), "trade-dup-1");
    } else {
        unreachable!();
    }

    // The second frame must be suppressed. Give the dispatch loop enough
    // headroom to process it; if dedup is wired correctly nothing arrives.
    let second = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Report(ExecutionReport::Fill(_))) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await;

    assert!(
        second.is_err(),
        "duplicate trade_id must not produce a second FillReport",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cross_source_dedup_skips_ws_trade_in_generate_fill_reports() {
    // WS dispatches a fill first; a subsequent HTTP reconciliation pull whose
    // window overlaps the live stream returns the same trade_id. The HTTP
    // path must drop the duplicate so the reconciler does not re-apply a
    // fill the live engine has already processed.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Reconciliation response carries one trade with the same trade_id the
    // WS will have already emitted, plus one fresh trade that should pass.
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [
            sample_trade_json("trade-shared-1", "ord-1", "ETH-PERP"),
            sample_trade_json("trade-fresh-1", "ord-2", "ETH-PERP"),
        ],
        "pagination": {"count": 2, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    // Push the shared trade through WS first so it enters the dedup set.
    let channel = format!("{TEST_SUBACCOUNT}.trades");
    let data = json!([sample_trade_json("trade-shared-1", "ord-1", "ETH-PERP")]);
    ws_state.push_notification(make_subscription_frame(&channel, &data));
    let ws_event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(ExecutionReport::Fill(_))),
        "WS FillReport for shared trade",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Fill(report)) = ws_event {
        assert_eq!(report.trade_id.as_str(), "trade-shared-1");
    } else {
        unreachable!();
    }

    // HTTP reconciliation now returns the same trade plus a fresh one; only
    // the fresh one should survive dedup.
    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc.client.generate_fill_reports(cmd).await.expect("fills");
    assert_eq!(reports.len(), 1, "shared trade must be deduplicated");
    assert_eq!(reports[0].trade_id.as_str(), "trade-fresh-1");

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_does_not_mark_unconsumed_trades_emitted() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-retry-1", "ord-1", "ETH-PERP")],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let generate = || {
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETH-PERP.DERIVE")),
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    let first = tc
        .client
        .generate_fill_reports(generate())
        .await
        .expect("first fill generation succeeds");
    let retry = tc
        .client
        .generate_fill_reports(generate())
        .await
        .expect("retry fill generation succeeds");

    assert_eq!(first.len(), 1);
    assert_eq!(retry.len(), 1);
    assert_eq!(first[0].trade_id.as_str(), "trade-retry-1");
    assert_eq!(retry[0].trade_id.as_str(), "trade-retry-1");

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_trades_failed_commission_conversion_does_not_record_dedup() {
    // The failed construction must not poison dedup for the same trade_id
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.trades");
    let mut bad_fee = sample_trade_json("trade-fee-ws-1", "ord-fee-ws-1", "ETH-PERP");
    bad_fee["trade_fee"] = json!("79228162514264337593543950335");
    ws_state.push_notification(make_subscription_frame(&channel, &json!([bad_fee])));
    ws_state.push_notification(make_subscription_frame(
        &channel,
        &json!([sample_trade_json(
            "trade-fee-ws-1",
            "ord-fee-ws-1",
            "ETH-PERP"
        )]),
    ));

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(ExecutionReport::Fill(_))),
        "FillReport after failed commission conversion",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event {
        assert_eq!(report.trade_id.as_str(), "trade-fee-ws-1");
        assert_eq!(report.commission.as_decimal(), dec!(0.5));
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_unrepresentable_commission_and_retries() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut bad_fee = sample_trade_json("trade-fee-rest-1", "ord-1", "ETH-PERP");
    bad_fee["trade_fee"] = json!("79228162514264337593543950335");
    *rest_state.trade_history_response.lock().await = json!({
        "trades": [
            bad_fee,
            sample_trade_json("trade-fee-rest-2", "ord-2", "ETH-PERP"),
        ],
        "pagination": {"count": 2, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let generate = || {
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("ETH-PERP.DERIVE")),
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    let error = tc
        .client
        .generate_fill_reports(generate())
        .await
        .expect_err("unrepresentable commission prevents a partial fill report");
    assert_eq!(
        error.to_string(),
        "failed to construct Derive fill \"trade-fee-rest-1\" for order \"ord-1\" on \"ETH-PERP\"",
    );
    assert!(tc.client.generate_mass_status(Some(1)).await.is_err());

    *rest_state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("trade-fee-rest-1", "ord-1", "ETH-PERP")],
        "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let retried = tc
        .client
        .generate_fill_reports(generate())
        .await
        .expect("retry fill generation succeeds");
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].trade_id.as_str(), "trade-fee-rest-1");

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_tracked_order_open_emits_order_accepted_once() {
    // Submit an order so its identity is registered, then push the venue's
    // `.orders` Open notice twice (the second simulates a reconnect replay).
    // The dispatch must route the first frame to a proper `OrderAccepted`
    // event and suppress the duplicate on the second.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-TRACKED-OPEN");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    // OrderSubmitted fires synchronously from `submit_order`.
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut frame = json!([order_json_with(
        "ord-tracked-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut frame).await;
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on first Open",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id.as_str(), "ord-tracked-1");
        // Identity fields captured at submit must propagate to the event.
        assert_eq!(accepted.strategy_id, StrategyId::from("S-1"));
        assert_eq!(accepted.instrument_id, instrument_id);
    } else {
        unreachable!();
    }

    // Replay the same Open frame. The dispatch must suppress the duplicate
    // Accepted and must not emit an OrderStatusReport fallback.
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Accepted(_))) => {
                    return Some("duplicate Accepted");
                }
                Some(ExecutionEvent::Report(ExecutionReport::Order(_))) => {
                    return Some("fallback OrderStatusReport");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "tracked replay must not emit further events, was {outcome:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_tracked_fill_emits_order_filled_and_dedupes_by_trade_id() {
    // The first trade recovers the signed order via REST before dispatch, and a replay is deduped
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-TRACKED-FILL");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let mut orders = json!([order_json_with(
        "ord-tracked-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "filled",
    )]);
    orders[0]["filled_amount"] = json!("1.000");
    correlate_with_submit(&ws_state, &mut orders).await;
    rest_state
        .get_order_responses
        .lock()
        .await
        .insert("ord-tracked-1".to_string(), orders[0].clone());

    let channel = format!("{TEST_SUBACCOUNT}.trades");
    let frame = json!([trade_json_with_label(
        "trade-tracked-1",
        "ord-tracked-1",
        "ETH-PERP",
        client_order_id.as_str(),
    )]);
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    // Synthesized Accepted lands before the Filled, in lifecycle order.
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "synthesized OrderAccepted",
    )
    .await;
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on tracked trade",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = event {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.trade_id.as_str(), "trade-tracked-1");
    } else {
        unreachable!();
    }

    // Replay the same trade. Dedup must drop it: no further Filled, no
    // fallback FillReport.
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Filled(_))) => {
                    return Some("duplicate Filled");
                }
                Some(ExecutionEvent::Report(ExecutionReport::Fill(_))) => {
                    return Some("fallback FillReport");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "replayed trade must be deduped, was {outcome:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_orders_filled_before_trades_still_emits_tracked_fill() {
    // Venue split-channel ordering: the `.orders` Filled notice can arrive
    // before the matching `.trades` record. The dispatch must keep the
    // tracked identity alive across that gap so the trade still emits
    // `OrderFilled` instead of falling through to `FillReport`.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-SPLIT-CHAN");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    // `.orders` Filled arrives first.
    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut orders_frame = json!([order_json_with(
        "ord-split-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_005_000_i64,
        "filled",
    )]);
    correlate_with_submit(&ws_state, &mut orders_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &orders_frame));
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "synthesized OrderAccepted from terminal `.orders` Filled",
    )
    .await;

    // Now the matching `.trades` frame lands. Must take the tracked path
    // and emit `OrderFilled`, not a `FillReport`.
    let trades_channel = format!("{TEST_SUBACCOUNT}.trades");
    let trades_frame = json!([trade_json_with_label(
        "trade-split-1",
        "ord-split-1",
        "ETH-PERP",
        client_order_id.as_str(),
    )]);
    ws_state.push_notification(make_subscription_frame(&trades_channel, &trades_frame));

    let event = drain_until(
        &mut tc.rx,
        |e| {
            matches!(
                e,
                ExecutionEvent::Order(OrderEventAny::Filled(_))
                    | ExecutionEvent::Report(ExecutionReport::Fill(_))
            )
        },
        "fill emission",
    )
    .await;

    match event {
        ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
            assert_eq!(filled.client_order_id, client_order_id);
            assert_eq!(filled.trade_id.as_str(), "trade-split-1");
        }
        ExecutionEvent::Report(_) => {
            panic!(
                "tracked fill must not fall back to FillReport when `.orders` Filled came first"
            );
        }
        _ => unreachable!(),
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_external_order_falls_back_to_status_report() {
    // A `.orders` frame whose label has no registered identity (external or
    // pre-existing order) must take the report path so the reconciler can
    // ingest the state without misrouted lifecycle events.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let frame = json!([order_json_with(
        "ord-external-1",
        "EXTERNAL-LABEL",
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(ExecutionReport::Order(_))),
        "OrderStatusReport for external order",
    )
    .await;

    if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event {
        assert_eq!(report.venue_order_id.as_str(), "ord-external-1");
        assert_eq!(
            report.client_order_id.map(|c| c.as_str().to_string()),
            Some("EXTERNAL-LABEL".to_string()),
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::canceled("cancelled", "canceled")]
#[case::expired("expired", "expired")]
#[tokio::test]
async fn test_ws_dispatch_tracked_terminal_status_emits_once_and_suppresses_replay(
    #[case] status: &str,
    #[case] expected: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-TERMINAL");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    // Distinct creation vs. last_update lets us verify which one each event
    // carries: the synthesized Accepted must use creation_timestamp, the
    // terminal event must use last_update_timestamp.
    let creation_ms: i64 = 1_700_000_000_000;
    let last_update_ms: i64 = 1_700_000_005_000;
    let expected_accepted_ns = UnixNanos::from((creation_ms as u64) * 1_000_000);
    let expected_terminal_ns = UnixNanos::from((last_update_ms as u64) * 1_000_000);

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut frame = json!([order_json_with(
        "ord-terminal-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        last_update_ms,
        status,
    )]);
    correlate_with_submit(&ws_state, &mut frame).await;
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let accepted_event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "synthesized OrderAccepted",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted_event {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id.as_str(), "ord-terminal-1");
        assert_eq!(
            accepted.ts_event, expected_accepted_ns,
            "synthesized Accepted must carry ts_accepted (creation_timestamp)",
        );
    } else {
        unreachable!();
    }

    match expected {
        "canceled" => {
            let event = drain_until(
                &mut tc.rx,
                |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
                "OrderCanceled",
            )
            .await;

            if let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event {
                assert_eq!(canceled.client_order_id, client_order_id);
                assert_eq!(canceled.venue_order_id.unwrap().as_str(), "ord-terminal-1");
                assert_eq!(canceled.ts_event, expected_terminal_ns);
            } else {
                unreachable!();
            }
        }
        "expired" => {
            let event = drain_until(
                &mut tc.rx,
                |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Expired(_))),
                "OrderExpired",
            )
            .await;

            if let ExecutionEvent::Order(OrderEventAny::Expired(expired)) = event {
                assert_eq!(expired.client_order_id, client_order_id);
                assert_eq!(expired.venue_order_id.unwrap().as_str(), "ord-terminal-1");
                assert_eq!(expired.ts_event, expected_terminal_ns);
            } else {
                unreachable!();
            }
        }
        _ => unreachable!("unexpected variant marker {expected}"),
    }

    ws_state.push_notification(make_subscription_frame(&channel, &frame));
    let replay = tokio::time::timeout(Duration::from_millis(200), tc.rx.recv()).await;
    assert!(
        replay.is_err(),
        "terminal replay emits no status or lifecycle event: {replay:?}"
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_tracked_rejected_emits_rejected_without_synthesized_accepted() {
    // Rejected is deliberately asymmetric with Canceled/Expired: a venue-side
    // rejection can precede any Accepted notice, so the dispatch must NOT
    // synthesize an Accepted before the Rejected event.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-REJECTED-WS");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut frame = json!([order_json_with(
        "ord-rej-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "rejected",
    )]);
    correlate_with_submit(&ws_state, &mut frame).await;
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    // The first lifecycle event that lands must be the Rejected itself, with
    // no synthesized Accepted preceding it.
    let event = drain_until(
        &mut tc.rx,
        |e| {
            matches!(
                e,
                ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Rejected(_),)
            )
        },
        "Rejected (without prior Accepted)",
    )
    .await;

    match event {
        ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) => {
            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.reason, "Order rejected by Derive");
            assert!(!rejected.due_post_only);
        }
        ExecutionEvent::Order(OrderEventAny::Accepted(_)) => {
            panic!("Rejected path must not synthesize OrderAccepted");
        }
        _ => unreachable!(),
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_post_only_cross_rejected_sets_due_post_only() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-POST-ONLY-WS");
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
        TimeInForce::Gtc,
        true,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut order_update = order_json_with(
        "ord-post-only-rej-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000_i64,
        "rejected",
    );
    order_update["cancel_reason"] = json!("Post only order cannot cross the market");
    order_update["time_in_force"] = json!("post_only");
    let mut frame = json!([order_update]);
    correlate_with_submit(&ws_state, &mut frame).await;
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let event = drain_until(
        &mut tc.rx,
        |e| {
            matches!(
                e,
                ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Rejected(_),)
            )
        },
        "post-only Rejected",
    )
    .await;

    match event {
        ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) => {
            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.reason, "Post only order cannot cross the market");
            assert!(rejected.due_post_only);
        }
        ExecutionEvent::Order(OrderEventAny::Accepted(_)) => {
            panic!("Rejected path must not synthesize OrderAccepted");
        }
        _ => unreachable!(),
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_jsonrpc_rejection_suppresses_stale_status() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.order_reply.lock().await = Some(json!({
        "error": {"code": -32602, "message": "Invalid params"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-FORGET-1");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "OrderRejected after JSON-RPC error",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let frame = json!([order_json_with(
        "ord-stale-after-reject",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_006_000_i64,
        "open",
    )]);
    ws_state.push_notification(make_subscription_frame(&channel, &frame));

    let replay = tokio::time::timeout(Duration::from_millis(200), tc.rx.recv()).await;
    assert!(
        replay.is_err(),
        "rejected order replay emits no status or acceptance: {replay:?}"
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ws_dispatch_filled_then_replayed_open_is_suppressed() {
    // After a tracked Filled, a replayed `.orders` Open (typical reconnect
    // replay window) must not re-emit OrderAccepted. The `contains_filled`
    // guard short-circuits the Accepted path.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-FILLED-REPLAY");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut filled_frame = json!([order_json_with(
        "ord-filled-replay",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_007_000_i64,
        "filled",
    )]);
    correlate_with_submit(&ws_state, &mut filled_frame).await;
    ws_state.push_notification(make_subscription_frame(&channel, &filled_frame));
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "synthesized OrderAccepted from Filled",
    )
    .await;

    // Replay an Open frame for the same CID. Must not re-emit OrderAccepted.
    let open_frame = json!([order_json_with(
        "ord-filled-replay",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_008_000_i64,
        "open",
    )]);
    ws_state.push_notification(make_subscription_frame(&channel, &open_frame));

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Accepted(_))) => {
                    return Some("duplicate Accepted after Filled");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "replayed Open after Filled must be suppressed, was {outcome:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_market_buy_full_lifecycle_emits_accepted_then_filled() {
    // TC-E01: market BUY end-to-end. Walks the dispatch path from submit
    // (OrderSubmitted + REST POST), through `.orders` Open (OrderAccepted),
    // `.trades` (OrderFilled with venue trade fields), and a trailing
    // `.orders` Filled which must be a no-op (Accepted is already marked
    // and tracked Filled emits only from the trade path).
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MKT-BUY-E01");

    // Market orders need top-of-book to compute the slippage bound; see
    // `test_submit_order_market_with_quote_uses_rounded_slippage_bound`.
    let quote = QuoteTick::new(
        instrument_id,
        Price::from("3500.00"),
        Price::from("3501.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    tc.cache
        .borrow_mut()
        .add_quote(quote)
        .expect("quote insert");

    let order = build_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-mkt-buy-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));

    let accepted = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on .orders Open",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id.as_str(), "ord-mkt-buy-1");
        assert_eq!(accepted.instrument_id, instrument_id);
    } else {
        unreachable!();
    }

    let trades_channel = format!("{TEST_SUBACCOUNT}.trades");
    let trade_frame = json!([trade_json_with_label(
        "trade-mkt-buy-1",
        "ord-mkt-buy-1",
        "ETH-PERP",
        client_order_id.as_str(),
    )]);
    ws_state.push_notification(make_subscription_frame(&trades_channel, &trade_frame));

    let filled = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on .trades",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.venue_order_id.as_str(), "ord-mkt-buy-1");
        assert_eq!(filled.trade_id.as_str(), "trade-mkt-buy-1");
        assert_eq!(filled.order_side, OrderSide::Buy);
        assert_eq!(filled.last_qty.as_decimal(), dec!(1));
        assert_eq!(filled.last_px.as_decimal(), dec!(3505));
    } else {
        unreachable!();
    }

    let filled_frame = json!([order_json_with(
        "ord-mkt-buy-1",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_003_000_i64,
        "filled",
    )]);
    ws_state.push_notification(make_subscription_frame(&orders_channel, &filled_frame));

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Accepted(_))) => {
                    return Some("duplicate Accepted after fill");
                }
                Some(ExecutionEvent::Order(OrderEventAny::Filled(_))) => {
                    return Some("duplicate Filled after fill");
                }
                Some(ExecutionEvent::Report(_)) => {
                    return Some("fallback report after tracked fill");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "trailing .orders Filled must be a no-op, was {outcome:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_jsonrpc_definitive_rejection_emits_order_cancel_rejected() {
    // TC-E40: a venue cancel for a definitive rejection (invalid params,
    // unknown order) must translate to OrderCancelRejected so the engine
    // clears the PendingCancel state. Uses `-32602` (invalid params), a
    // non-retryable JSON-RPC code per `is_retryable_jsonrpc_code`.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_reply.lock().await = Some(json!({
        "error": {"code": -32602, "message": "Order already canceled"}
    }));
    let mut tc = build_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("STRAT-CXL-E40"),
        Some(VenueOrderId::from("ord-already-canceled")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::CancelRejected(_))),
        "OrderCancelRejected on definitive JSON-RPC error",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) = event {
        assert_eq!(
            rejected.client_order_id,
            ClientOrderId::from("STRAT-CXL-E40")
        );
        assert_eq!(
            rejected.venue_order_id.map(|v| v.as_str().to_string()),
            Some("ord-already-canceled".to_string()),
        );
        let reason = rejected.reason.as_str();
        assert!(
            reason.contains("-32602") && reason.contains("already canceled"),
            "unexpected cancel-reject reason: {reason}",
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::internal_error(-32603)]
#[case::order_confirmation_timeout(9000)]
#[case::engine_confirmation_timeout(9001)]
#[tokio::test]
async fn test_cancel_order_jsonrpc_ambiguous_does_not_emit_cancel_rejected(#[case] code: i64) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_reply.lock().await = Some(json!({
        "error": {"code": code, "message": "Internal venue error"}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("STRAT-CXL-RETRY"),
        Some(VenueOrderId::from("ord-retry-1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_orders.lock().await.is_empty() }
        },
        "cancel posted",
    )
    .await;

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::CancelRejected(_))) => {
                    return Some("unexpected OrderCancelRejected on retryable code");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "retryable JSON-RPC code must not emit OrderCancelRejected, was {outcome:?}",
    );

    assert_eq!(ws_state.cancelled_orders.lock().await.len(), 1);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case(-32602, "Invalid params")]
#[case(-32603, "Internal venue error")]
#[tokio::test]
async fn test_cancel_all_orders_bulk_failures_emit_no_order_events(
    #[case] code: i64,
    #[case] message: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *ws_state.cancel_by_instrument_reply.lock().await = Some(json!({
        "error": {"code": code, "message": message}
    }));
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancel_by_instrument_calls.lock().await.is_empty() }
        },
        "cancel_by_instrument posted",
    )
    .await;

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(event)) => return Some(event),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "bulk failure has no per-order outcome to emit, was {outcome:?}",
    );
    assert!(ws_state.cancel_all_calls.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_buy_side_with_no_open_orders_is_noop() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = CancelAllOrders::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        Some(OrderSide::Buy),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_all_orders(cmd).expect("cancel_all Ok");

    // Intentional quiet window: `wait_until_async` cannot prove absence of a future cancel.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancels = ws_state.cancelled_orders.lock().await;
    assert!(
        cancels.is_empty(),
        "no cancels should be sent when open_orders is empty, saw {}",
        cancels.len(),
    );
    assert!(ws_state.cancelled_trigger_orders.lock().await.is_empty());
    assert!(ws_state.cancel_by_instrument_calls.lock().await.is_empty(),);
    assert!(rest_state.open_orders_calls.lock().await.is_empty());
    assert_eq!(rest_state.trigger_orders_calls.lock().await.len(), 2);
    let cancel_all = ws_state.cancel_all_calls.lock().await;
    assert!(
        cancel_all.is_empty(),
        "private/cancel_all must not be invoked for side-filtered command, saw {}",
        cancel_all.len(),
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_query_order_unparsable_response_does_not_emit_report() {
    // query_order swallows deserialize failures so callers do not get a
    // partial / invalid OrderStatusReport. Use a response that the
    // DeriveOrder serde shape cannot parse.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_order_response.lock().await = json!({});
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = QueryOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        InstrumentId::from("ETH-PERP.DERIVE"),
        ClientOrderId::from("STRAT-Q-UNK"),
        Some(VenueOrderId::from("ord-unknown-1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.query_order(cmd).expect("query_order Ok");

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Report(ExecutionReport::Order(_))) => {
                    return Some("unexpected OrderStatusReport");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "unparsable get_order response must not emit a report, was {outcome:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_open_no_filter_returns_all_instruments() {
    // TC-E84: with `open_only=true` and no instrument filter, the
    // reconciler must see every open order the venue returns, regardless of
    // instrument. Caller-side filtering is the only knob for narrowing.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.open_orders_response.lock().await = json!({
        "orders": [
            order_json_with("ord-eth-1", "L-ETH-1", "buy", "ETH-PERP", 100, "open"),
            order_json_with("ord-eth-2", "L-ETH-2", "sell", "ETH-PERP", 101, "open"),
            order_json_with("ord-btc-1", "L-BTC-1", "buy", "BTC-PERP", 102, "open"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_order_status_reports(&cmd)
        .await
        .expect("reports");
    assert_eq!(reports.len(), 3);

    let mut by_voi: std::collections::HashMap<&str, &OrderStatusReport> =
        std::collections::HashMap::new();

    for r in &reports {
        by_voi.insert(r.venue_order_id.as_str(), r);
    }

    let eth1 = by_voi.get("ord-eth-1").expect("ord-eth-1 present");
    assert_eq!(
        eth1.client_order_id.map(|c| c.as_str().to_string()),
        Some("L-ETH-1".to_string()),
    );
    assert_eq!(eth1.instrument_id.symbol.as_str(), "ETH-PERP");
    assert_eq!(eth1.order_side, Some(OrderSide::Buy));

    let eth2 = by_voi.get("ord-eth-2").expect("ord-eth-2 present");
    assert_eq!(eth2.order_side, Some(OrderSide::Sell));

    let btc1 = by_voi.get("ord-btc-1").expect("ord-btc-1 present");
    assert_eq!(btc1.instrument_id.symbol.as_str(), "BTC-PERP");

    // History endpoint must NOT be touched: open_only routes via get_open_orders.
    assert!(rest_state.order_history_calls.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_returns_long_short_and_flat() {
    // TC-E85: positions with mixed signs must round-trip with the correct
    // `position_side`. Flats are preserved (the reconciler decides how to
    // treat them; the adapter does not pre-filter).
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.positions_response.lock().await = json!({
        "positions": [
            sample_position_json("ETH-PERP", "3"),
            sample_position_json("BTC-PERP", "-1.5"),
            sample_position_json("SOL-PERP", "0"),
        ],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_position_status_reports(&cmd)
        .await
        .expect("positions");
    assert_eq!(reports.len(), 3);

    let by_symbol: std::collections::HashMap<&str, &PositionStatusReport> = reports
        .iter()
        .map(|r| (r.instrument_id.symbol.as_str(), r))
        .collect();

    let eth = by_symbol.get("ETH-PERP").expect("ETH-PERP present");
    assert_eq!(eth.position_side, PositionSide::Long);
    assert_eq!(eth.signed_decimal_qty, dec!(3));

    let btc = by_symbol.get("BTC-PERP").expect("BTC-PERP present");
    assert_eq!(btc.position_side, PositionSide::Short);
    assert_eq!(btc.signed_decimal_qty, dec!(-1.5));

    let sol = by_symbol.get("SOL-PERP").expect("SOL-PERP present");
    assert_eq!(sol.position_side, PositionSide::Flat);
    assert_eq!(sol.signed_decimal_qty, dec!(0));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_paginates_across_multiple_pages() {
    // TC-E86: the adapter walks `pagination.num_pages` and merges trades
    // across calls. Two pages with one trade each must produce two reports
    // and two GET calls.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![
        json!({
            "trades": [sample_trade_json("trade-page-1", "ord-A", "ETH-PERP")],
            "pagination": {"count": 2, "num_pages": 2},
            "subaccount_id": TEST_SUBACCOUNT,
        }),
        json!({
            "trades": [sample_trade_json("trade-page-2", "ord-B", "ETH-PERP")],
            "pagination": {"count": 2, "num_pages": 2},
            "subaccount_id": TEST_SUBACCOUNT,
        }),
    ];
    let mut tc = build_report_client(rest_state.clone(), ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc.client.generate_fill_reports(cmd).await.expect("fills");

    let mut trade_ids: Vec<&str> = reports.iter().map(|r| r.trade_id.as_str()).collect();
    trade_ids.sort_unstable();
    assert_eq!(trade_ids, vec!["trade-page-1", "trade-page-2"]);

    let calls = rest_state.trade_history_calls.lock().await;
    assert_eq!(calls.len(), 2, "must request both pages");
    assert_eq!(calls[0]["page"].as_u64(), Some(1));
    assert_eq!(calls[0]["page_size"].as_u64(), Some(500));
    assert_eq!(calls[1]["page"].as_u64(), Some(2));
    assert_eq!(calls[1]["page_size"].as_u64(), Some(500));

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_option_call_buy_limit_full_lifecycle() {
    // Group 10 / Option call buy: exercises the adapter against an
    // `instrument_type=option` instrument shape. The dispatch must accept
    // option instrument_id strings (`ETH-20260626-3500-C.DERIVE`) and walk
    // the same lifecycle as perps.
    let (mut tc, ws_state) =
        build_connected_option_client("ETH-20260626-3500-C", "C", "3500").await;
    drain_initial_account_state(&mut tc).await;

    let instrument_id = InstrumentId::from("ETH-20260626-3500-C.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-OPT-CALL-BUY");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("100"),
        Quantity::from("1.00"),
    );
    submit_cached_order(&tc, &order);

    drain_order_submitted(&mut tc).await;
    wait_for_private_order_post(&ws_state).await;

    {
        let posts = ws_state.submitted_orders.lock().await;
        assert_eq!(
            posts[0]["instrument_name"].as_str(),
            Some("ETH-20260626-3500-C"),
        );
        assert_eq!(posts[0]["direction"].as_str(), Some("buy"));
        assert_eq!(posts[0]["order_type"].as_str(), Some("limit"));
    }

    let mut open_frame = json!([order_json_with(
        "ord-opt-call-1",
        client_order_id.as_str(),
        "buy",
        "ETH-20260626-3500-C",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    push_orders_update(&ws_state, &open_frame);

    let accepted = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on option Open",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.instrument_id, instrument_id);
    } else {
        unreachable!();
    }

    let trade_frame = json!([trade_json_with_label(
        "trade-opt-call-1",
        "ord-opt-call-1",
        "ETH-20260626-3500-C",
        client_order_id.as_str(),
    )]);
    push_trades_update(&ws_state, &trade_frame);

    let filled = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on option .trades",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.trade_id.as_str(), "trade-opt-call-1");
        assert_eq!(filled.order_side, OrderSide::Buy);
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_option_put_sell_limit_full_lifecycle() {
    // Group 10 / Option put sell: mirror of the call-buy test on a put
    // instrument (`-P` suffix, `option_type=P`).
    let (mut tc, ws_state) =
        build_connected_option_client("ETH-20260626-3500-P", "P", "3500").await;
    drain_initial_account_state(&mut tc).await;

    let instrument_id = InstrumentId::from("ETH-20260626-3500-P.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-OPT-PUT-SELL");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Price::from("80"),
        Quantity::from("0.50"),
    );
    submit_cached_order(&tc, &order);

    drain_order_submitted(&mut tc).await;
    wait_for_private_order_post(&ws_state).await;

    {
        let posts = ws_state.submitted_orders.lock().await;
        assert_eq!(
            posts[0]["instrument_name"].as_str(),
            Some("ETH-20260626-3500-P"),
        );
        assert_eq!(posts[0]["direction"].as_str(), Some("sell"));
    }

    let mut open_frame = json!([order_json_with(
        "ord-opt-put-1",
        client_order_id.as_str(),
        "sell",
        "ETH-20260626-3500-P",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    push_orders_update(&ws_state, &open_frame);

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on option put Open",
    )
    .await;

    let trade_frame = json!([{
        "direction": "sell",
        "index_price": "3500",
        "instrument_name": "ETH-20260626-3500-P",
        "is_transfer": false,
        "label": client_order_id.as_str(),
        "liquidity_role": "taker",
        "mark_price": "80",
        "order_id": "ord-opt-put-1",
        "quote_id": null,
        "realized_pnl": "0",
        "subaccount_id": TEST_SUBACCOUNT,
        "timestamp": 1_700_000_002_000_i64,
        "trade_amount": "0.5",
        "trade_fee": "0.1",
        "trade_id": "trade-opt-put-1",
        "trade_price": "80",
        "tx_hash": "0xabc",
        "batch_status": "Settled",
        "wallet": "0xwallet",
    }]);
    push_trades_update(&ws_state, &trade_frame);

    let filled = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on option put .trades",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.trade_id.as_str(), "trade-opt-put-1");
        assert_eq!(filled.order_side, OrderSide::Sell);
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_option_order_resolves_option_instrument_for_signing() {
    // Group 10 / signing: the adapter resolves the option-specific
    // instrument record (option_details, base_asset_sub_id, tick_size=1)
    // when submitting an option order. We assert the get_instrument
    // request carries the option name (so the right asset is used for the
    // EIP-712 trade-module signing payload) and that the POST body uses
    // the same name.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_instrument_response.lock().await =
        option_instrument_json("ETH-20260626-3500-C", "C", "3500");
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");
    wait_for_private_subscription(&ws_state).await;

    let instrument_id = InstrumentId::from("ETH-20260626-3500-C.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-OPT-SIGN");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("100"),
        Quantity::from("1.00"),
    );
    submit_cached_order(&tc, &order);

    wait_for_private_order_post(&ws_state).await;

    let instrument_calls = rest_state.get_instrument_calls.lock().await;
    assert_eq!(instrument_calls.len(), 1);
    assert_eq!(
        instrument_calls[0]["instrument_name"].as_str(),
        Some("ETH-20260626-3500-C"),
    );
    drop(instrument_calls);

    let posts = ws_state.submitted_orders.lock().await;
    let body = &posts[0];
    assert_eq!(
        body["instrument_name"].as_str(),
        Some("ETH-20260626-3500-C"),
    );
    assert_eq!(body["direction"].as_str(), Some("buy"));
    assert_eq!(body["order_type"].as_str(), Some("limit"));
    assert_eq!(body["label"].as_str(), Some("STRAT-OPT-SIGN"));
    // The signed payload carries a non-empty signature and a nonce; the
    // venue-side verification would fail if asset_address / sub_id from
    // the option record were not used.
    assert!(body["signature"].as_str().unwrap().starts_with("0x"));
    assert!(body["nonce"].as_str().unwrap().parse::<u64>().unwrap() > 1_700_000_000_000_000_000);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_option_fok_limit_posts_fok_and_emits_filled() {
    // TC-E99: option FOK limit orders use the ordinary option signing path
    // but must preserve the FOK instruction sent to the venue.
    let (mut tc, ws_state) =
        build_connected_option_client("ETH-20260626-3500-C", "C", "3500").await;
    drain_initial_account_state(&mut tc).await;

    let instrument_id = InstrumentId::from("ETH-20260626-3500-C.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-OPT-FOK");
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("100"),
        Quantity::from("1.00"),
        TimeInForce::Fok,
        false,
    );
    submit_cached_order(&tc, &order);

    drain_order_submitted(&mut tc).await;
    wait_for_private_order_post(&ws_state).await;

    {
        let posts = ws_state.submitted_orders.lock().await;
        assert_eq!(
            posts[0]["instrument_name"].as_str(),
            Some("ETH-20260626-3500-C"),
        );
        assert_eq!(posts[0]["time_in_force"].as_str(), Some("fok"));
        assert_eq!(posts[0]["order_type"].as_str(), Some("limit"));
    }

    let mut open_frame = json!([order_json_with(
        "ord-opt-fok-1",
        client_order_id.as_str(),
        "buy",
        "ETH-20260626-3500-C",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    push_orders_update(&ws_state, &open_frame);

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on option FOK Open",
    )
    .await;

    let trade_frame = json!([trade_json_with_label(
        "trade-opt-fok-1",
        "ord-opt-fok-1",
        "ETH-20260626-3500-C",
        client_order_id.as_str(),
    )]);
    push_trades_update(&ws_state, &trade_frame);

    let filled = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on option FOK .trades",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.venue_order_id.as_str(), "ord-opt-fok-1");
        assert_eq!(filled.trade_id.as_str(), "trade-opt-fok-1");
        assert_eq!(filled.order_side, OrderSide::Buy);
        assert_eq!(filled.last_qty.as_decimal(), dec!(1));
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_cancel_option_order_posts_private_cancel_and_emits_canceled() {
    // TC-E100: option cancels must keep the option symbol on private/cancel
    // and route the terminal `.orders` update back to the tracked order.
    let (mut tc, ws_state) =
        build_connected_option_client("ETH-20260626-3500-C", "C", "3500").await;
    drain_initial_account_state(&mut tc).await;

    let instrument_id = InstrumentId::from("ETH-20260626-3500-C.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-OPT-CANCEL");
    let venue_order_id = VenueOrderId::from("ord-opt-cancel-1");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("100"),
        Quantity::from("1.00"),
    );
    submit_cached_order(&tc, &order);

    drain_order_submitted(&mut tc).await;
    wait_for_private_order_post(&ws_state).await;

    let mut open_frame = json!([order_json_with(
        venue_order_id.as_str(),
        client_order_id.as_str(),
        "buy",
        "ETH-20260626-3500-C",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    push_orders_update(&ws_state, &open_frame);

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on option Open",
    )
    .await;

    let cancel = CancelOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("DERIVE")),
        StrategyId::from("S-1"),
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    tc.client.cancel_order(cancel).expect("cancel_order Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_orders.lock().await.is_empty() }
        },
        "private/cancel posted",
    )
    .await;

    {
        let posts = ws_state.cancelled_orders.lock().await;
        assert_eq!(
            posts[0]["instrument_name"].as_str(),
            Some("ETH-20260626-3500-C"),
        );
        assert_eq!(posts[0]["order_id"].as_str(), Some("ord-opt-cancel-1"));
        assert!(ws_state.cancelled_trigger_orders.lock().await.is_empty());
    }

    let cancel_frame = json!([order_json_with(
        "ord-opt-cancel-1",
        client_order_id.as_str(),
        "buy",
        "ETH-20260626-3500-C",
        1_700_000_002_000_i64,
        "cancelled",
    )]);
    push_orders_update(&ws_state, &cancel_frame);

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Canceled(_))),
        "OrderCanceled on option cancel",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event {
        assert_eq!(canceled.client_order_id, client_order_id);
        assert_eq!(
            canceled.venue_order_id.map(|v| v.as_str().to_string()),
            Some("ord-opt-cancel-1".to_string()),
        );
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_option_position() {
    // TC-E101: option positions use the same reconciliation report path, but
    // the instrument id must preserve the full option symbol.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut option_position = sample_position_json("ETH-20260626-3500-C", "-2");
    option_position["instrument_type"] = json!("option");
    option_position["average_price"] = json!("80");
    *rest_state.positions_response.lock().await = json!({
        "positions": [option_position],
        "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(rest_state, ws_state).await;
    tc.client.connect().await.expect("connect succeeds");

    let cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-20260626-3500-C.DERIVE")),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = tc
        .client
        .generate_position_status_reports(&cmd)
        .await
        .expect("positions");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id.symbol.as_str(),
        "ETH-20260626-3500-C"
    );
    assert_eq!(reports[0].position_side, PositionSide::Short);
    assert_eq!(reports[0].signed_decimal_qty, dec!(-2));
    assert_eq!(reports[0].avg_px_open, Some(dec!(80)));
    assert_eq!(
        reports[0].avg_px_open_reconciliation,
        AvgPxReconciliation::OpeningOnly
    );

    tc.client.disconnect().await.expect("disconnect");
}

async fn build_connected_option_client(
    instrument_name: &str,
    option_type: &str,
    strike: &str,
) -> (TestClient, WsState) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_instrument_response.lock().await =
        option_instrument_json(instrument_name, option_type, strike);

    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");
    wait_for_private_subscription(&ws_state).await;

    (tc, ws_state)
}

async fn wait_for_private_subscription(ws_state: &WsState) {
    wait_until(
        || {
            let state = (*ws_state).clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;
}

async fn drain_initial_account_state(tc: &mut TestClient) {
    for _ in 0..2 {
        let _ = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Account(_)),
            "initial AccountState",
        )
        .await;
    }
}

fn submit_cached_order(tc: &TestClient, order: &OrderAny) {
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(order))
        .expect("submit Ok");
}

async fn drain_order_submitted(tc: &mut TestClient) {
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
}

async fn wait_for_private_order_post(ws_state: &WsState) {
    wait_until(
        || {
            let state = (*ws_state).clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;
}

async fn correlate_with_submit(ws_state: &WsState, data: &mut Value) {
    wait_until(
        || async {
            !ws_state.submitted_orders.lock().await.is_empty()
                || !ws_state.submitted_trigger_orders.lock().await.is_empty()
        },
        "signed submission posted",
    )
    .await;

    let submissions = ws_state.submitted_orders.lock().await;
    let triggers = ws_state.submitted_trigger_orders.lock().await;

    for row in data.as_array_mut().unwrap() {
        let submit = submissions
            .iter()
            .chain(triggers.iter())
            .find(|submit| submit["label"] == row["label"])
            .expect("signed order for the notification label");
        row["nonce"] = submit["nonce"].clone();
    }
}

fn push_orders_update(ws_state: &WsState, data: &Value) {
    let channel = format!("{TEST_SUBACCOUNT}.orders");
    ws_state.push_notification(make_subscription_frame(&channel, data));
}

fn push_trades_update(ws_state: &WsState, data: &Value) {
    let channel = format!("{TEST_SUBACCOUNT}.trades");
    ws_state.push_notification(make_subscription_frame(&channel, data));
}

#[rstest]
#[tokio::test]
async fn test_second_submit_resolves_instrument_from_cache_without_refetch() {
    // The instrument cache is keyed by InstrumentId over an AtomicMap: once an
    // order resolves an instrument via public/get_instrument, a later order for
    // the same instrument must be served from the cache rather than re-fetched.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let first = build_limit_order(
        instrument_id,
        ClientOrderId::from("STRAT-CACHE-1"),
        OrderSide::Buy,
        Price::from("100"),
        Quantity::from("1.0"),
    );
    tc.cache
        .borrow_mut()
        .add_order(first.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&first))
        .expect("submit Ok");

    // Insert precedes the signed POST, so once the first order is on the wire
    // the cache is populated and the second submit cannot race the fetch.
    wait_until(
        || {
            let state = ws_state.clone();
            async move { state.submitted_orders.lock().await.len() == 1 }
        },
        "first private/order posted",
    )
    .await;

    let second = build_limit_order(
        instrument_id,
        ClientOrderId::from("STRAT-CACHE-2"),
        OrderSide::Buy,
        Price::from("100"),
        Quantity::from("1.0"),
    );
    tc.cache
        .borrow_mut()
        .add_order(second.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&second))
        .expect("submit Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { state.submitted_orders.lock().await.len() == 2 }
        },
        "second private/order posted",
    )
    .await;

    assert_eq!(rest_state.get_instrument_calls.lock().await.len(), 1);

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_market_sell_full_lifecycle_emits_accepted_then_filled() {
    // TC-E02: market SELL mirror of TC-E01. Verifies the dispatch path is
    // side-agnostic and that `OrderFilled.order_side` is taken from the
    // tracked identity (Sell) rather than the trade frame.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-MKT-SELL-E02");

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("3500.00"),
        Price::from("3501.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    tc.cache
        .borrow_mut()
        .add_quote(quote)
        .expect("quote insert");

    let order = build_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");

    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    {
        let posts = ws_state.submitted_orders.lock().await;
        assert_eq!(posts[0]["direction"].as_str(), Some("sell"));
        assert_eq!(posts[0]["order_type"].as_str(), Some("market"));
    }

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-mkt-sell-1",
        client_order_id.as_str(),
        "sell",
        "ETH-PERP",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));

    let accepted = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on .orders Open",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.venue_order_id.as_str(), "ord-mkt-sell-1");
        assert_eq!(accepted.instrument_id, instrument_id);
    } else {
        unreachable!();
    }

    // Inline rather than `trade_json_with_label` so the frame's direction
    // matches the order side. Identity drives OrderFilled.order_side, but
    // keeping the frame realistic avoids confusion in regression diffs.
    let trades_channel = format!("{TEST_SUBACCOUNT}.trades");
    let trade_frame = json!([{
        "direction": "sell",
        "index_price": "3500",
        "instrument_name": "ETH-PERP",
        "is_transfer": false,
        "label": client_order_id.as_str(),
        "liquidity_role": "taker",
        "mark_price": "3500",
        "order_id": "ord-mkt-sell-1",
        "quote_id": null,
        "realized_pnl": "0",
        "subaccount_id": TEST_SUBACCOUNT,
        "timestamp": 1_700_000_002_000_i64,
        "trade_amount": "1",
        "trade_fee": "0.5",
        "trade_id": "trade-mkt-sell-1",
        "trade_price": "3495",
        "tx_hash": "0xabc",
        "batch_status": "Settled",
        "wallet": "0xwallet",
    }]);
    ws_state.push_notification(make_subscription_frame(&trades_channel, &trade_frame));

    let filled = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on .trades",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.venue_order_id.as_str(), "ord-mkt-sell-1");
        assert_eq!(filled.trade_id.as_str(), "trade-mkt-sell-1");
        assert_eq!(filled.order_side, OrderSide::Sell);
        assert_eq!(filled.last_qty.as_decimal(), dec!(1));
        assert_eq!(filled.last_px.as_decimal(), dec!(3495));
    } else {
        unreachable!();
    }

    let filled_frame = json!([order_json_with(
        "ord-mkt-sell-1",
        client_order_id.as_str(),
        "sell",
        "ETH-PERP",
        1_700_000_003_000_i64,
        "filled",
    )]);
    ws_state.push_notification(make_subscription_frame(&orders_channel, &filled_frame));

    let outcome = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Accepted(_))) => {
                    return Some("duplicate Accepted after fill");
                }
                Some(ExecutionEvent::Order(OrderEventAny::Filled(_))) => {
                    return Some("duplicate Filled after fill");
                }
                Some(ExecutionEvent::Report(_)) => {
                    return Some("fallback report after tracked fill");
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        outcome.is_err(),
        "trailing .orders Filled must be a no-op, was {outcome:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_spot_buy_limit_full_lifecycle() {
    // Spot (ERC-20) buy: exercises the adapter against an
    // `instrument_type=erc20` instrument (`ETH-USDC`). Spot reuses the Trade
    // module signing path, so submit/open/fill must walk the same lifecycle
    // as perps and options with no execution-side branch.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_instrument_response.lock().await = spot_instrument_json("ETH-USDC");
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-USDC.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-SPOT-BUY");
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("2000.0"),
        Quantity::from("0.10"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "OrderSubmitted",
    )
    .await;
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted",
    )
    .await;

    {
        let posts = ws_state.submitted_orders.lock().await;
        assert_eq!(posts[0]["instrument_name"].as_str(), Some("ETH-USDC"));
        assert_eq!(posts[0]["direction"].as_str(), Some("buy"));
        assert_eq!(posts[0]["order_type"].as_str(), Some("limit"));
        // reduce_only must be absent: this is a plain spot open.
        assert!(posts[0].get("reduce_only").is_none());
    }

    let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
    let mut open_frame = json!([order_json_with(
        "ord-spot-1",
        client_order_id.as_str(),
        "buy",
        "ETH-USDC",
        1_700_000_001_000_i64,
        "open",
    )]);
    correlate_with_submit(&ws_state, &mut open_frame).await;
    ws_state.push_notification(make_subscription_frame(&orders_channel, &open_frame));

    let accepted = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "OrderAccepted on spot Open",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted {
        assert_eq!(accepted.client_order_id, client_order_id);
        assert_eq!(accepted.instrument_id, instrument_id);
        assert_eq!(accepted.venue_order_id.as_str(), "ord-spot-1");
    } else {
        unreachable!();
    }

    let trades_channel = format!("{TEST_SUBACCOUNT}.trades");
    let trade_frame = json!([{
        "direction": "buy",
        "index_price": "2000",
        "instrument_name": "ETH-USDC",
        "is_transfer": false,
        "label": client_order_id.as_str(),
        "liquidity_role": "taker",
        "mark_price": "2000",
        "order_id": "ord-spot-1",
        "quote_id": null,
        "realized_pnl": "0",
        "subaccount_id": TEST_SUBACCOUNT,
        "timestamp": 1_700_000_002_000_i64,
        "trade_amount": "0.1",
        "trade_fee": "0",
        "trade_id": "trade-spot-1",
        "trade_price": "2000",
        "tx_hash": "0xabc",
        "batch_status": "Settled",
        "wallet": "0xwallet",
    }]);
    ws_state.push_notification(make_subscription_frame(&trades_channel, &trade_frame));

    let filled = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))),
        "OrderFilled on spot .trades",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled {
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.trade_id.as_str(), "trade-spot-1");
        assert_eq!(filled.order_side, OrderSide::Buy);
        assert_eq!(filled.last_qty.as_decimal(), dec!(0.1));
        assert_eq!(filled.last_px.as_decimal(), dec!(2000));
    } else {
        unreachable!();
    }

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_spot_reduce_only_is_denied_locally() {
    // Derive spot has no position concept, so reduce-only can never reduce
    // anything; the venue rejects it unconditionally (11025). The adapter
    // short-circuits that deterministic outcome with a local OrderDenied and
    // never posts to the venue. Perp/option reduce-only is untouched.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    // The guard reads the engine cache to classify the instrument as spot
    // (CurrencyPair), so register the parsed ETH-USDC record first.
    let derive_instrument: DeriveInstrument =
        serde_json::from_value(spot_instrument_json("ETH-USDC")).expect("spot instrument parses");
    let instrument = parse_derive_instrument_any(&derive_instrument, UnixNanos::default())
        .expect("parse succeeds")
        .expect("spot instrument produced");
    tc.cache
        .borrow_mut()
        .add_instrument(instrument)
        .expect("instrument insert");

    let instrument_id = InstrumentId::from("ETH-USDC.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-SPOT-RO");
    let order = build_reduce_only_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Price::from("2000.0"),
        Quantity::from("0.10"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Denied(_))),
        "OrderDenied for spot reduce-only",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
        assert_eq!(denied.client_order_id, client_order_id);
        assert_eq!(denied.reason.as_str(), "UNSUPPORTED_REDUCE_ONLY");
    } else {
        unreachable!();
    }

    // The order must never reach the venue.
    assert!(ws_state.submitted_orders.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_perp_reduce_only_reaches_venue() {
    // The other half of the spot guard's invariant: reduce-only on a
    // derivative (perp) must NOT be blocked locally. The venue's perp
    // reduce-only rejection is conditional on position state, so the order
    // must reach `/private/order` with `reduce_only: true` and emit no local
    // Denied/Rejected. Guards against the guard over-matching all instruments.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Default get_instrument returns the ETH-PERP perp record.
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-PERP-RO");
    let order = build_reduce_only_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.submitted_orders.lock().await.is_empty() }
        },
        "private/order posted for reduce-only perp",
    )
    .await;

    {
        let posts = ws_state.submitted_orders.lock().await;
        assert_eq!(posts[0]["instrument_name"].as_str(), Some("ETH-PERP"));
        assert_eq!(posts[0]["reduce_only"].as_bool(), Some(true));
    }

    // No local Denied/Rejected should have been emitted for the perp.
    let blocked = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match tc.rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Denied(_))) => return Some("denied"),
                Some(ExecutionEvent::Order(OrderEventAny::Rejected(_))) => return Some("rejected"),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;

    assert!(
        blocked.is_err(),
        "reduce-only perp must not be blocked locally, was {blocked:?}",
    );

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_spot_reduce_only_lazy_resolution_is_rejected() {
    // Same invariant as the deny test, but via the lazy instrument path: the
    // core cache is empty at submit time, so the synchronous deny is skipped
    // and the order resolves through `public/get_instrument`. The in-task net
    // must still keep the reduce-only spot order off the venue. OrderSubmitted
    // has already fired, so this surfaces as OrderRejected rather than Denied.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_instrument_response.lock().await = spot_instrument_json("ETH-USDC");
    let mut tc = build_client(rest_state, ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("ETH-USDC.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-SPOT-RO-LAZY");
    let order = build_reduce_only_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Price::from("2000.0"),
        Quantity::from("0.10"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "OrderRejected for lazily-resolved spot reduce-only",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert!(
            rejected.reason.contains("reduce-only"),
            "unexpected reject reason: {}",
            rejected.reason,
        );
    } else {
        unreachable!();
    }

    // The order must never reach the venue.
    assert!(ws_state.submitted_orders.lock().await.is_empty());

    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_lazy_instrument_fetch_failure_rejects_and_clears_tracking() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.get_instrument_response.lock().await = json!({
        "id": 1,
        "error": {"code": 11000, "message": "instrument not found"},
    });
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");

    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial AccountState",
    )
    .await;

    let instrument_id = InstrumentId::from("SOL-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-LAZY-FETCH-FAIL");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("150.0"))
        .build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&order))
        .expect("submit Ok");

    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Rejected(_))),
        "OrderRejected for failed lazy instrument resolution",
    )
    .await;

    if let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event {
        assert_eq!(rejected.client_order_id, client_order_id);
        assert!(
            rejected.reason.contains("instrument resolution failed:"),
            "unexpected reject reason: {}",
            rejected.reason,
        );
    } else {
        unreachable!();
    }

    assert!(ws_state.submitted_orders.lock().await.is_empty());

    // Restore instrument resolution and verify a follow-up submit succeeds.
    *rest_state.get_instrument_response.lock().await = Value::Null;
    let retry_cid = ClientOrderId::from("STRAT-LAZY-FETCH-RETRY");
    let retry_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(instrument_id)
        .client_order_id(retry_cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("150.0"))
        .build();
    tc.cache
        .borrow_mut()
        .add_order(retry_order.clone(), None, None, false)
        .expect("cache insert");
    tc.client
        .submit_order(submit_cmd(&retry_order))
        .expect("retry submit Ok");

    wait_until_async(
        || async { ws_state.submitted_orders.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        ws_state.submitted_orders.lock().await[0]["label"],
        json!(retry_cid.as_str())
    );

    tc.client.disconnect().await.expect("disconnect");
}

async fn query_order_report(
    tc: &mut TestClient,
    cmd: &GenerateOrderStatusReport,
) -> OrderStatusReport {
    tc.client
        .query_order(QueryOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            cmd.instrument_id.unwrap(),
            cmd.client_order_id.unwrap(),
            None,
            cmd.command_id,
            cmd.ts_init,
            None,
            None,
            None,
        ))
        .expect("query_order succeeds");

    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_))),
        "OrderStatusReport event",
    )
    .await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        unreachable!();
    };

    *report
}

#[rstest]
#[case("0", None, "1.5", false)]
#[case("0.3", None, "1.2", false)]
#[case("0.3", Some("0.2"), "1.0", false)]
#[case::restored_alias_without_rest_link("0.3", Some("0.2"), "1.0", true)]
#[case("0.300000000000000000", None, "1.2", false)]
#[tokio::test]
async fn test_modify_order_signs_native_remaining_amount_with_fresh_filled_guard(
    #[case] current_filled: &str,
    #[case] ancestor_filled: Option<&str>,
    #[case] expected_child_amount: &str,
    #[case] restored_alias: bool,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let cid = ClientOrderId::from("NATIVE-REPLACE-AMOUNTS");
    let old_id = VenueOrderId::from("native-current-leg");
    let mut current = order_json_with(
        old_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    current["last_update_timestamp"] = json!(1_700_000_002_000_i64);
    current["amount"] = json!("1.000");
    current["filled_amount"] = json!(current_filled);

    if let Some(filled) = ancestor_filled {
        if !restored_alias {
            current["replaced_order_id"] = json!("native-ancestor-leg");
        }

        let mut ancestor = order_json_with(
            "native-ancestor-leg",
            cid.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_000_000,
            "cancelled",
        );
        ancestor["filled_amount"] = json!(filled);
        rest_state
            .get_order_responses
            .lock()
            .await
            .insert("native-ancestor-leg".to_string(), ancestor);
    }

    rest_state
        .get_order_responses
        .lock()
        .await
        .insert(old_id.to_string(), current.clone());
    let mut accepted = current.clone();
    accepted["filled_amount"] = json!("0");
    accepted["last_update_timestamp"] = json!(1_700_000_001_000_i64);
    *ws_state.order_reply.lock().await = Some(json!({"result": {"order": accepted, "trades": []}}));
    let mut replacement = order_json_with(
        "native-next-leg",
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    replacement["amount"] = json!(expected_child_amount);
    replacement["filled_amount"] = json!("0");
    replacement["replaced_order_id"] = json!(old_id.as_str());
    let mut cancelled = current;
    cancelled["order_status"] = json!("cancelled");
    *ws_state.replace_reply.lock().await =
        Some(json!({"result": {"order": replacement, "cancelled_order": cancelled, "trades": []}}));
    let mut tc = build_report_client(rest_state.clone(), ws_state.clone()).await;
    let order = build_limit_order(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );

    if restored_alias {
        let mut restored = accepted_order(
            order.clone(),
            VenueOrderId::from("native-ancestor-leg"),
            AccountId::from("DERIVE-001"),
        );
        restored
            .apply(OrderEventAny::Updated(OrderUpdated::new(
                restored.trader_id(),
                restored.strategy_id(),
                instrument_id,
                cid,
                Quantity::from("1.000"),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                Some(old_id),
                Some(restored.account_id().unwrap()),
                Some(Price::from("3500.00")),
                None,
                None,
                false,
                None,
            )))
            .unwrap();
        add_order_to_cache(&tc.cache, restored, Some(ClientId::from("DERIVE")));
    }

    tc.client.connect().await.unwrap();
    drain_initial_account_state(&mut tc).await;
    if !restored_alias {
        submit_cached_order(&tc, &order);
        drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "original acceptance",
        )
        .await;
    }

    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            Some(old_id),
            Some(Quantity::from("1.500")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Updated(_))),
        "replacement target",
    )
    .await
    else {
        panic!("expected Updated");
    };

    let writes = ws_state.replace_orders.lock().await;
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0]["amount"]
            .as_str()
            .unwrap()
            .parse::<rust_decimal::Decimal>()
            .unwrap(),
        expected_child_amount
            .parse::<rust_decimal::Decimal>()
            .unwrap()
    );
    assert_eq!(
        writes[0]["expected_filled_amount"]
            .as_str()
            .expect("exact native guard is mandatory")
            .parse::<rust_decimal::Decimal>()
            .unwrap(),
        current_filled.parse::<rust_decimal::Decimal>().unwrap()
    );
    assert_eq!(writes[0]["order_id_to_cancel"], json!(old_id.as_str()));
    assert_eq!(updated.client_order_id, cid);
    assert_eq!(updated.instrument_id, instrument_id);
    assert_eq!(updated.quantity, Quantity::from("1.500"));
    assert_eq!(updated.price, Some(Price::from("3505.00")));
    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from("native-next-leg"))
    );
    assert_eq!(
        rest_state.get_order_calls.lock().await.len(),
        1 + usize::from(ancestor_filled.is_some())
    );
    drop(writes);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::stable("stable", None)]
#[case::short("short", Some("incomplete Derive"))]
#[case::repeated("repeated", Some("Derive pagination made no progress"))]
#[case::empty("empty", Some("Derive pagination made no progress"))]
#[case::negative("negative", Some("Invalid Derive page count"))]
#[case::overflow("overflow", Some("Invalid Derive page count"))]
#[case::limit("limit", Some("Derive page count exceeds collection limit"))]
#[case::negative_count("negative_count", Some("Invalid Derive record count"))]
#[case::changing_count("changing_count", Some("Derive page count changed during collection"))]
#[case::expanding("expanding", Some("Derive page count changed during collection"))]
#[case::shrinking("shrinking", Some("Derive page count changed during collection"))]
#[tokio::test]
async fn test_private_report_pagination_rejects_incomplete_pages(
    #[case] scenario: &str,
    #[case] expected_error: Option<&str>,
    #[values(false, true)] fills: bool,
) {
    let state = RestState::default();
    configure_private_pagination(&state, scenario, fills).await;
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = if fills {
        tc.client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(InstrumentId::from("ETH-PERP.DERIVE")),
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .map(|reports| {
                reports
                    .into_iter()
                    .map(|report| report.venue_order_id)
                    .collect::<Vec<_>>()
            })
    } else {
        tc.client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                false,
                Some(InstrumentId::from("ETH-PERP.DERIVE")),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .map(|reports| {
                reports
                    .into_iter()
                    .map(|report| report.venue_order_id)
                    .collect::<Vec<_>>()
            })
    };

    if let Some(expected) = expected_error {
        assert!(format!("{:#}", result.unwrap_err()).contains(expected));
    } else {
        let mut expected = vec![
            VenueOrderId::from("page-order-1"),
            VenueOrderId::from("page-order-2"),
        ];

        if !fills {
            expected.push(VenueOrderId::from("ord-mock-1"));
        }

        assert_eq!(result.unwrap(), expected);
    }

    let requests = if fills {
        state.trade_history_calls.lock().await.clone()
    } else {
        state.order_history_calls.lock().await.clone()
    };

    assert_eq!(
        requests.len(),
        match scenario {
            "negative" | "overflow" | "empty" | "limit" | "negative_count" | "short" => 1,
            "changing_count" | "expanding" | "shrinking" => 6,
            _ => 2,
        }
    );
    assert_eq!(requests[0]["page"], json!(1));
    assert_eq!(requests[0]["page_size"], json!(500));

    if requests.len() == 2 {
        assert_eq!(requests[1]["page"], json!(2));
    }

    tc.client.disconnect().await.unwrap();
}

async fn configure_private_pagination(state: &RestState, scenario: &str, fills: bool) {
    let first = pagination_record(fills, 1);
    let second = if scenario == "repeated" {
        first.clone()
    } else {
        pagination_record(fills, 2)
    };

    let first_count: i64 = match scenario {
        "short" => 1,
        "negative" => -1,
        "overflow" => 4_294_967_296,
        "limit" => 1_001,
        "shrinking" => 3,
        _ => 2,
    };

    let second_count: i64 = match scenario {
        "expanding" => 3,
        "shrinking" => 1,
        _ => first_count,
    };

    let field = if fills { "trades" } else { "orders" };
    let mut first_page = json!({"pagination": {"count": 2, "num_pages": first_count}, "subaccount_id": TEST_SUBACCOUNT});
    first_page[field] = json!(if scenario == "empty" {
        vec![]
    } else {
        vec![first]
    });

    if scenario == "negative_count" {
        first_page["pagination"]["count"] = json!(-1);
    }

    let mut second_page = json!({"pagination": {"count": 2, "num_pages": second_count}, "subaccount_id": TEST_SUBACCOUNT});
    second_page[field] = json!([second]);
    if scenario == "changing_count" {
        second_page["pagination"]["count"] = json!(3);
    }

    let mut pages = vec![first_page.clone(), second_page.clone()];
    if matches!(scenario, "changing_count" | "expanding" | "shrinking") {
        pages.extend([
            first_page.clone(),
            second_page.clone(),
            first_page,
            second_page,
        ]);
    }

    if fills {
        *state.trade_history_pages.lock().await = pages;
    } else {
        *state.order_history_pages.lock().await = pages;
    }
}

fn pagination_record(fills: bool, page: u8) -> Value {
    let order_id = format!("page-order-{page}");
    let label = format!("PAGE-{page}");
    if fills {
        trade_json_with_label(&format!("page-trade-{page}"), &order_id, "ETH-PERP", &label)
    } else {
        order_json_with(
            &order_id,
            &label,
            "buy",
            "ETH-PERP",
            1_700_000_000_000 + i64::from(page) * 1000,
            "cancelled",
        )
    }
}

#[rstest]
#[case::direct_current(0)]
#[case::direct_parent(1)]
#[case::bulk(2)]
#[case::mass_engine(3)]
#[case::mass_manager(4)]
#[case::bounded_engine(5)]
#[case::bounded_manager(6)]
#[case::reversed_engine(7)]
#[case::reversed_manager(8)]
#[case::duplicate_engine(9)]
#[case::duplicate_manager(10)]
#[case::worker_single_current(11)]
#[case::worker_single_parent(12)]
#[case::worker_bulk(13)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_replacement_reports_project_logical_quantity_and_average(
    #[case] route: u8,
    #[values(false, true)] terminal: bool,
    #[values(false, true)] closed_cache: bool,
    #[values(false, true)] ancestor_history_only: bool,
    #[values("cancelled", "expired", "filled")] ancestor_status: &str,
) {
    let state = RestState::default();
    let cid = ClientOrderId::from("LOGICAL-REPLACEMENT");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let parent_id = VenueOrderId::from("logical-parent");
    let current_id = VenueOrderId::from("logical-current");

    let bounded = matches!(route, 5 | 6);
    let epoch_ms = if bounded {
        get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000 - 2_000
    } else {
        1_700_000_000_000
    };

    let parent_created_ms = epoch_ms - if bounded { 120_000 } else { 0 };

    let (child_filled, cumulative_filled, average, native_status, report_status) = if terminal {
        ("1.2", "1.500", dec!(3504), "filled", OrderStatus::Filled)
    } else {
        (
            "0.2",
            "0.500",
            dec!(3502),
            "open",
            OrderStatus::PartiallyFilled,
        )
    };

    let mut parent = order_json_with(
        parent_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        i64::try_from(epoch_ms + 1_000).unwrap(),
        ancestor_status,
    );
    parent["creation_timestamp"] = json!(parent_created_ms);
    parent["amount"] = json!(if ancestor_status == "filled" {
        "0.3"
    } else {
        "1.0"
    });
    parent["filled_amount"] = json!("0.3");
    parent["average_price"] = json!("3500");
    let mut current = order_json_with(
        current_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        i64::try_from(epoch_ms + 2_000).unwrap(),
        native_status,
    );
    current["creation_timestamp"] = json!(epoch_ms + 1_500);
    current["amount"] = json!("1.2");
    current["filled_amount"] = json!(child_filled);
    current["average_price"] = json!("3505");
    current["limit_price"] = json!("3505.00");
    current["replaced_order_id"] = Value::Null;

    configure_replacement_order_reports(
        &state,
        parent,
        current,
        route,
        terminal,
        ancestor_history_only,
    )
    .await;
    let mut parent_fill = trade_json_with_label(
        "logical-parent-fill",
        parent_id.as_str(),
        "ETH-PERP",
        cid.as_str(),
    );
    parent_fill["timestamp"] = json!(epoch_ms + 1_000);
    parent_fill["trade_amount"] = json!("0.3");
    parent_fill["trade_price"] = json!("3500");
    parent_fill["trade_fee"] = json!("0.03");
    let mut child_fill = trade_json_with_label(
        "logical-child-fill",
        current_id.as_str(),
        "ETH-PERP",
        cid.as_str(),
    );
    child_fill["timestamp"] = json!(epoch_ms + 2_000);
    child_fill["trade_amount"] = json!(child_filled);
    child_fill["trade_price"] = json!("3505");
    child_fill["trade_fee"] = json!("0.05");

    let trades = if matches!(route, 9 | 10) {
        vec![child_fill, parent_fill.clone(), parent_fill]
    } else {
        vec![child_fill, parent_fill]
    };

    *state.trade_history_response.lock().await = json!({"trades": trades, "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    let mut position = sample_position_json("ETH-PERP", cumulative_filled);
    position["average_price"] = json!(average.to_string());
    *state.positions_response.lock().await =
        json!({"positions": [position], "subaccount_id": TEST_SUBACCOUNT});
    let mut tc = build_report_client(state, WsState::default()).await;
    let mut restored = accepted_order(
        build_limit_order(
            instrument_id,
            cid,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        parent_id,
        AccountId::from("DERIVE-001"),
    );
    restored
        .apply(OrderEventAny::Updated(OrderUpdated::new(
            restored.trader_id(),
            restored.strategy_id(),
            instrument_id,
            cid,
            Quantity::from("1.500"),
            UUID4::new(),
            UnixNanos::from(2),
            UnixNanos::from(2),
            false,
            Some(current_id),
            restored.account_id(),
            Some(Price::from("3505.00")),
            None,
            None,
            false,
            None,
        )))
        .unwrap();

    if closed_cache {
        restored
            .apply(OrderEventAny::Canceled(OrderCanceled::new(
                restored.trader_id(),
                restored.strategy_id(),
                instrument_id,
                cid,
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(3),
                false,
                Some(current_id),
                Some(AccountId::from("DERIVE-001")),
                None,
                None,
            )))
            .unwrap();
    }

    add_order_to_cache(&tc.cache, restored, Some(ClientId::from("DERIVE")));
    tc.client.connect().await.unwrap();
    let mut mass = None;

    let reports = match route {
        11 | 12 => {
            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(instrument_id),
                Some(cid),
                Some(if route == 12 { parent_id } else { current_id }),
                None,
                None,
                None,
            );

            vec![
                finish_report_task(
                    tc.client
                        .generate_order_status_report_task(&command)
                        .unwrap(),
                )
                .await
                .unwrap()
                .unwrap(),
            ]
        }
        13 => {
            let command = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                !terminal,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            );

            finish_report_task(
                tc.client
                    .generate_order_status_reports_task(&command)
                    .unwrap(),
            )
            .await
            .unwrap()
        }
        0 | 1 => vec![
            tc.client
                .generate_order_status_report(&GenerateOrderStatusReport::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    Some(instrument_id),
                    Some(cid),
                    Some(if route == 1 { parent_id } else { current_id }),
                    None,
                    None,
                    None,
                ))
                .await
                .unwrap()
                .unwrap(),
        ],
        2 => tc
            .client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                !terminal,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap(),
        3..=10 => {
            let value = tc
                .client
                .generate_mass_status(bounded.then_some(1))
                .await
                .unwrap()
                .unwrap();
            let reports = value.order_reports().into_values().collect();
            mass = Some(value);
            reports
        }
        _ => unreachable!(),
    };

    let owned: Vec<_> = reports
        .iter()
        .filter(|report| report.client_order_id == Some(cid) && report.venue_order_id == current_id)
        .collect();
    assert_eq!(owned.len(), 1);
    let report = owned[0];
    assert_eq!(report.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.venue_order_id, current_id);
    assert_eq!(report.order_side, Some(OrderSide::Buy));
    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.quantity, Quantity::from("1.500"));
    assert_eq!(report.filled_qty, Quantity::from(cumulative_filled));
    assert_eq!(report.avg_px, Some(average));
    assert_eq!(report.price, Some(Price::from("3505.00")));
    assert_eq!(
        report.ts_accepted,
        UnixNanos::from(parent_created_ms * 1_000_000)
    );
    assert_eq!(
        report.ts_last,
        UnixNanos::from((epoch_ms + 2_000) * 1_000_000)
    );
    assert_eq!(report.order_status, report_status);
    assert_eq!(
        reports
            .iter()
            .filter(|report| report.venue_order_id == parent_id)
            .count(),
        usize::from((3..=10).contains(&route) || matches!(route, 2 | 13) && terminal),
    );

    tc.client.disconnect().await.unwrap();

    if let Some(mass) = mass {
        assert!(mass.reports_complete());
        let fills = mass.fill_reports();
        assert_eq!(fills.len(), 2);
        let parent = &fills[&parent_id];
        let child = &fills[&current_id];
        assert_eq!(parent.len(), 1);
        assert_eq!(child.len(), 1);
        assert_eq!(parent[0].venue_order_id, parent_id);
        assert_eq!(parent[0].client_order_id, Some(cid));
        assert_eq!(parent[0].trade_id, TradeId::from("logical-parent-fill"));
        assert_eq!(parent[0].last_qty, Quantity::from("0.300"));
        assert_eq!(parent[0].last_px, Price::from("3500.00"));
        assert_eq!(parent[0].commission, Money::from("0.03 USDC"));
        assert_eq!(child[0].venue_order_id, current_id);
        assert_eq!(child[0].client_order_id, Some(cid));
        assert_eq!(child[0].trade_id, TradeId::from("logical-child-fill"));
        assert_eq!(
            child[0].last_qty,
            Quantity::from_decimal_dp(child_filled.parse().unwrap(), 3).unwrap()
        );
        assert_eq!(child[0].last_px, Price::from("3505.00"));
        assert_eq!(child[0].commission, Money::from("0.05 USDC"));

        reconcile_replacement_reports(
            tc,
            &mass,
            report,
            parent_id,
            child_filled,
            closed_cache,
            route.is_multiple_of(2),
        );
    }
}

async fn configure_replacement_order_reports(
    state: &RestState,
    parent: Value,
    current: Value,
    route: u8,
    terminal: bool,
    ancestor_history_only: bool,
) {
    let parent_lookup = if ancestor_history_only {
        json!({"id": 1, "error": {"code": 11006, "message": "Does not exist", "data": null}})
    } else {
        parent.clone()
    };

    state.get_order_responses.lock().await.insert(
        parent["order_id"].as_str().unwrap().to_string(),
        parent_lookup,
    );
    state.get_order_responses.lock().await.insert(
        current["order_id"].as_str().unwrap().to_string(),
        current.clone(),
    );
    *state.open_orders_response.lock().await = json!({"orders": if terminal { vec![] } else { vec![current.clone()] }, "subaccount_id": TEST_SUBACCOUNT});

    let mut history = if terminal {
        vec![parent.clone(), current]
    } else {
        vec![parent.clone()]
    };

    if matches!(route, 5 | 6) && !ancestor_history_only {
        history.retain(|order| order["order_id"] != parent["order_id"].as_str().unwrap());
    }

    if matches!(route, 7 | 8) {
        history.reverse();
    }

    *state.order_history_response.lock().await = json!({"orders": history, "pagination": {"count": history.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
}

fn reconcile_replacement_reports(
    tc: TestClient,
    mass: &ExecutionMassStatus,
    expected: &OrderStatusReport,
    parent_id: VenueOrderId,
    child_filled: &str,
    closed_cache: bool,
    use_manager: bool,
) {
    let cid = expected.client_order_id.unwrap();
    let current_id = expected.venue_order_id;
    let instrument_id = expected.instrument_id;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), tc.cache.clone(), None);
    engine.register_client(Box::new(tc.client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, tc.cache.clone(), ExecutionManagerConfig::default()).unwrap();

    let expected_status = if closed_cache && expected.order_status != OrderStatus::Filled {
        OrderStatus::Canceled
    } else {
        expected.order_status
    };

    for _ in 0..2 {
        if use_manager {
            manager.reconcile_execution_mass_status(mass, &engine);
        } else {
            engine.borrow_mut().reconcile_execution_mass_status(mass);
        }

        let cache = tc.cache.borrow();
        let order = cache.order(&cid).unwrap();

        let events: Vec<_> = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(order.quantity(), Quantity::from("1.500"));
        assert_eq!(order.filled_qty(), expected.filled_qty);
        assert_eq!(order.venue_order_id(), Some(current_id));
        assert_eq!(order.avg_px(), expected.avg_px);
        assert_eq!(
            order.commissions().get(&Currency::USDC()),
            Some(&Money::from("0.08 USDC"))
        );
        assert_eq!(
            order
                .events()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Updated(_)))
                .count(),
            1
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].venue_order_id, parent_id);
        assert_eq!(events[0].trade_id, TradeId::from("logical-parent-fill"));
        assert_eq!(events[0].last_qty, Quantity::from("0.300"));
        assert_eq!(events[0].last_px, Price::from("3500.00"));
        assert_eq!(events[0].commission, Some(Money::from("0.03 USDC")));
        assert_eq!(events[1].venue_order_id, current_id);
        assert_eq!(events[1].trade_id, TradeId::from("logical-child-fill"));
        assert_eq!(events[1].last_qty, Quantity::from(child_filled));
        assert_eq!(events[1].last_px, Price::from("3505.00"));
        assert_eq!(events[1].commission, Some(Money::from("0.05 USDC")));
        assert_eq!(order.status(), expected_status);
        assert_eq!(order.trade_ids().len(), 2);
        let positions = cache.positions_open(
            None,
            Some(&instrument_id),
            None,
            Some(&AccountId::from("DERIVE-001")),
            None,
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, order.filled_qty());
        assert_eq!(positions[0].commissions(), vec![Money::from("0.08 USDC")]);
    }
}

#[rstest]
#[case::second_page("second_page", None, 2)]
#[case::different_id("different_id", Some("Does not exist"), 1)]
#[case::different_error("different_error", Some("Permission error"), 0)]
#[case::foreign_account("foreign_account", Some("subaccount"), 1)]
#[case::foreign_instrument(
    "foreign_instrument",
    Some("is for BTC-PERP but report requested ETH-PERP.DERIVE"),
    1
)]
#[case::bad_pagination("bad_pagination", Some("Invalid Derive page count"), 1)]
#[tokio::test]
async fn test_order_lookup_falls_back_to_exact_scoped_history(
    #[case] scenario: &str,
    #[case] expected_error: Option<&str>,
    #[case] history_calls: usize,
) {
    let state = RestState::default();
    let cid = ClientOrderId::from("HISTORY-LOOKUP");
    let native_id = VenueOrderId::from("history-exact-order");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let mut native = order_json_with(
        native_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "cancelled",
    );

    let error_code = if scenario == "different_error" {
        11000
    } else {
        11006
    };

    let message = if scenario == "different_error" {
        "Permission error"
    } else {
        "Does not exist"
    };

    state.get_order_responses.lock().await.insert(
        native_id.to_string(),
        json!({"id": 1, "error": {"code": error_code, "message": message, "data": null}}),
    );

    match scenario {
        "different_id" => native["order_id"] = json!("same-label-other-order"),
        "foreign_account" => native["subaccount_id"] = json!(TEST_SUBACCOUNT + 1),
        "foreign_instrument" => native["instrument_name"] = json!("BTC-PERP"),
        _ => {}
    }

    let mut page = json!({"orders": [native.clone()], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    if scenario == "bad_pagination" {
        page["pagination"]["num_pages"] = json!(-1);
    }

    if scenario == "second_page" {
        let other = order_json_with(
            "history-first-order",
            cid.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "cancelled",
        );
        *state.order_history_pages.lock().await = vec![
            json!({"orders": [other], "pagination": {"count": 2, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT}),
            json!({"orders": [native], "pagination": {"count": 2, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT}),
        ];
    } else {
        *state.order_history_response.lock().await = page;
    }

    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc
        .client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(cid),
            Some(native_id),
            None,
            None,
            None,
        ))
        .await;

    if let Some(expected) = expected_error {
        assert!(format!("{:#}", result.unwrap_err()).contains(expected));
    } else {
        let report = result.unwrap().unwrap();
        assert_eq!(report.venue_order_id, native_id);
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.account_id, AccountId::from("DERIVE-001"));
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.quantity, Quantity::from("1.000"));
        assert_eq!(report.filled_qty, Quantity::from("0.000"));
    }

    let calls = state.order_history_calls.lock().await;
    assert_eq!(calls.len(), history_calls);

    for (index, call) in calls.iter().enumerate() {
        assert_eq!(call["page"], json!(index + 1));
        assert_eq!(call["page_size"], json!(500));
        assert_eq!(call["subaccount_id"], json!(TEST_SUBACCOUNT));
        assert_eq!(call["instrument_name"], json!("ETH-PERP"));
    }

    drop(calls);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::open("open", false)]
#[case::open_pending("open", true)]
#[case::terminal("terminal", false)]
#[case::terminal_pending("terminal", true)]
#[case::malformed("malformed", false)]
#[case::malformed_pending("malformed", true)]
#[case::empty_pending("empty", true)]
#[tokio::test]
async fn test_startup_refuses_unproved_replacement_before_private_connection(
    #[case] scenario: &str,
    #[case] pending: bool,
    #[values(false, true)] scoped: bool,
) {
    let state = RestState::default();
    let ws = WsState::default();
    let cid = ClientOrderId::from("RESTART-UNPROVED");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let old_id = VenueOrderId::from("restart-old-leg");
    let mut child = order_json_with(
        "restart-unknown-child",
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        if scenario == "open" { "open" } else { "filled" },
    );
    child["replaced_order_id"] = Value::Null;
    if scenario == "malformed" {
        child["order_status"] = json!("unknown-native-state");
    }

    let children = if scenario == "empty" {
        vec![]
    } else {
        vec![child]
    };

    *state.open_orders_response.lock().await = json!({"orders": if scenario == "open" { children.clone() } else { vec![] }, "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({"orders": if scenario == "open" { vec![] } else { children.clone() }, "pagination": {"count": if scenario == "open" { 0 } else { children.len() }, "num_pages": i32::from(scenario != "open" && !children.is_empty())}, "subaccount_id": TEST_SUBACCOUNT});

    let mut tc = build_report_client_with_config(state.clone(), ws.clone(), None, |mut config| {
        config.load_ids = scoped.then(|| vec![InstrumentId::from("BTC-PERP.DERIVE")]);
        config
    })
    .await;

    let mut restored = accepted_order(
        build_limit_order(
            instrument_id,
            cid,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        old_id,
        AccountId::from("DERIVE-001"),
    );

    if pending {
        restored
            .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                restored.trader_id(),
                restored.strategy_id(),
                instrument_id,
                cid,
                restored.account_id(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                Some(old_id),
                None,
                None,
            )))
            .unwrap();
    }

    add_order_to_cache(&tc.cache, restored, Some(ClientId::from("DERIVE")));
    let error = tc.client.connect().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for RESTART-UNPROVED"
    );
    assert!(!tc.client.is_connected());
    assert_eq!(ws.connection_count.load(Ordering::SeqCst), 0);
    assert!(ws.login_frames.lock().await.is_empty());
    assert!(ws.subscribe_frames.lock().await.is_empty());
    assert!(ws.replace_orders.lock().await.is_empty());
    assert!(ws.cancelled_orders.lock().await.is_empty());
    assert!(ws.cancelled_labels.lock().await.is_empty());

    {
        let cache = tc.cache.borrow();
        let cached = cache.order(&cid).unwrap();
        assert_eq!(cached.venue_order_id(), Some(old_id));
        assert_eq!(
            cached.status(),
            if pending {
                OrderStatus::PendingUpdate
            } else {
                OrderStatus::Accepted
            }
        );
        assert_eq!(cached.quantity(), Quantity::from("1.000"));
    }

    while let Ok(event) = tc.rx.try_recv() {
        assert!(!matches!(event, ExecutionEvent::Order(_)));
    }

    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case("zero_amount", "Invalid native replacement amount or filled amount")]
#[case(
    "negative_filled",
    "Invalid native replacement amount or filled amount"
)]
#[case("excess_filled", "Invalid native replacement amount or filled amount")]
#[case("filled_precision", "financial input exceeds 12 fractional digits")]
#[case(
    "closed_current",
    "Native replacement target is not open; current binding requires reconciliation"
)]
#[case("open_ancestor", "Native replacement ancestor is not closed")]
#[case("cycle", "Cyclic native replacement ancestry")]
#[case(
    "ancestor_negative",
    "Invalid native replacement amount or filled amount"
)]
#[case("side", "Native replacement order side does not match")]
#[case("order_type", "Native replacement order type does not match")]
#[case(
    "target_below_filled",
    "requested quantity is below native cumulative fills"
)]
#[tokio::test]
async fn test_modify_order_denies_invalid_native_replacement_chain_before_write(
    #[case] invalid_field: &str,
    #[case] expected_reason: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let cid = ClientOrderId::from("NATIVE-REPLACE-BOUNDS");
    let old_id = VenueOrderId::from("native-current-leg");
    let accepted = order_json_with(
        old_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    let mut current = accepted.clone();
    current["last_update_timestamp"] = json!(1_700_000_002_000_i64);
    current["filled_amount"] = json!("0");
    match invalid_field {
        "zero_amount" => current["amount"] = json!("0"),
        "negative_filled" => current["filled_amount"] = json!("-0.1"),
        "excess_filled" => current["filled_amount"] = json!("1.1"),
        "filled_precision" => current["filled_amount"] = json!("0.0000000000001"),
        "closed_current" => current["order_status"] = json!("cancelled"),
        "cycle" => current["replaced_order_id"] = json!(old_id.as_str()),
        "side" => current["direction"] = json!("sell"),
        "order_type" => current["order_type"] = json!("market"),
        "target_below_filled" => {
            current["amount"] = json!("2");
            current["filled_amount"] = json!("1.6");
        }
        "open_ancestor" | "ancestor_negative" => {
            current["replaced_order_id"] = json!("native-ancestor-leg");
            let mut ancestor = order_json_with(
                "native-ancestor-leg",
                cid.as_str(),
                "buy",
                "ETH-PERP",
                1_700_000_000_000,
                "cancelled",
            );

            if invalid_field == "open_ancestor" {
                ancestor["order_status"] = json!("open");
            } else {
                ancestor["filled_amount"] = json!("-0.1");
            }

            rest_state
                .get_order_responses
                .lock()
                .await
                .insert("native-ancestor-leg".to_string(), ancestor);
        }
        _ => unreachable!(),
    }

    rest_state
        .get_order_responses
        .lock()
        .await
        .insert(old_id.to_string(), current);
    *ws_state.order_reply.lock().await = Some(json!({"result": {"order": accepted, "trades": []}}));
    let mut tc = build_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    drain_initial_account_state(&mut tc).await;
    let order = build_limit_order(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    submit_cached_order(&tc, &order);
    drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "original acceptance",
    )
    .await;
    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            Some(old_id),
            Some(Quantity::from("1.500")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(rejected)) = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(_)),
        "native chain rejection",
    )
    .await
    else {
        panic!("expected matching command rejection");
    };

    assert_eq!(rejected.client_order_id, cid);
    assert_eq!(rejected.instrument_id, instrument_id);
    assert_eq!(rejected.venue_order_id, Some(old_id));
    assert_eq!(rejected.reason, expected_reason);
    assert_eq!(ws_state.replace_orders.lock().await.len(), 0);
    assert_eq!(
        rest_state.get_order_calls.lock().await.len(),
        if invalid_field.starts_with("ancestor_") || invalid_field == "open_ancestor" {
            2
        } else {
            1
        }
    );
    assert!(tc.rx.try_recv().is_err());
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case("none", "1.500", OrderStatus::PartiallyFilled)]
#[case("none", "2.000", OrderStatus::Filled)]
#[case("trade", "1.500", OrderStatus::PartiallyFilled)]
#[case("trade", "2.000", OrderStatus::Filled)]
#[case("order", "1.500", OrderStatus::PartiallyFilled)]
#[case("order", "2.000", OrderStatus::Filled)]
#[tokio::test]
async fn test_modify_order_applies_target_before_synchronous_or_early_fill(
    #[case] notification_first: &str,
    #[case] filled_amount: &str,
    #[case] expected_status: OrderStatus,
) {
    let ws_state = WsState::default();
    let client_order_id = ClientOrderId::from("STRAT-REPLACE-FILL");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let original = order_json_with(
        "ord-original",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    *ws_state.order_reply.lock().await = Some(json!({"result": {"order": original, "trades": []}}));

    let mut replacement = order_json_with(
        "ord-replacement",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        if expected_status == OrderStatus::Filled {
            "filled"
        } else {
            "open"
        },
    );

    replacement["amount"] = json!("2.000");
    replacement["filled_amount"] = json!(filled_amount);
    replacement["limit_price"] = json!("3505.00");
    replacement["signed_limit_price"] = Value::Null;
    replacement["replaced_order_id"] = json!("ord-original");
    let mut trade = trade_json_with_label(
        "replace-fill-1",
        "ord-replacement",
        "ETH-PERP",
        client_order_id.as_str(),
    );
    trade["trade_amount"] = json!(filled_amount);
    *ws_state.replace_reply.lock().await = Some(json!({"result": {
        "order": replacement.clone(), "cancelled_order": order_json_with("ord-original", client_order_id.as_str(), "buy", "ETH-PERP", 1_700_000_002_000, "cancelled"), "trades": [trade.clone()],
    }}));
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let mut order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();

    for expected in ["submitted", "accepted"] {
        let event = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(_)),
            expected,
        )
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        assert_eq!(
            event.event_type(),
            if expected == "submitted" {
                OrderEventType::Submitted
            } else {
                OrderEventType::Accepted
            }
        );
        order.apply(event).unwrap();
    }

    if notification_first == "trade" {
        *ws_state.replace_notification_before_reply.lock().await = Some(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.trades"),
            &json!([trade.clone()]),
        ));
    }

    if notification_first == "order" {
        *ws_state.replace_notification_before_reply.lock().await = Some(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.orders"),
            &json!([replacement]),
        ));
    }

    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("ord-original")),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "replacement update before fill",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event else {
        panic!("expected update before fill: {event:?}")
    };

    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from("ord-replacement"))
    );
    assert_eq!(updated.quantity, Quantity::from("2.000"));
    assert_eq!(updated.price, Some(Price::from("3505.00")));
    order.apply(OrderEventAny::Updated(updated)).unwrap();
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "replacement fill",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = event else {
        panic!("expected fill: {event:?}")
    };

    assert_eq!(filled.client_order_id, client_order_id);
    assert_eq!(filled.venue_order_id, VenueOrderId::from("ord-replacement"));
    assert_eq!(filled.trade_id, TradeId::from("replace-fill-1"));
    assert_eq!(filled.last_qty, Quantity::from(filled_amount));
    assert_eq!(filled.last_px, Price::from("3505.00"));
    assert_eq!(filled.commission, Some(Money::from("0.50 USDC")));
    order.apply(OrderEventAny::Filled(filled)).unwrap();
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([trade]),
    ));
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([order_json_with(
            "ord-original",
            client_order_id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_003_000,
            "cancelled"
        )]),
    ));
    assert_eq!(order.status(), expected_status);
    assert_eq!(order.quantity(), Quantity::from("2.000"));
    assert_eq!(order.filled_qty(), Quantity::from(filled_amount));
    assert_eq!(
        order.leaves_qty().as_decimal(),
        dec!(2) - Quantity::from(filled_amount).as_decimal()
    );
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from("ord-replacement"))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    assert_eq!(ws_state.replace_orders.lock().await.len(), 1);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case(false, false)]
#[case(true, false)]
#[case(false, true)]
#[case(true, true)]
#[tokio::test]
async fn test_submit_order_dedupes_response_fills_and_private_updates(
    #[case] notification_first: bool,
    #[case] partial_cancel: bool,
) {
    let ws_state = WsState::default();
    let client_order_id = ClientOrderId::from("STRAT-RESPONSE-FILL");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let mut response_order = order_json_with(
        "ord-response",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        if partial_cancel {
            "cancelled"
        } else {
            "filled"
        },
    );

    response_order["filled_amount"] = json!(if partial_cancel { "0.500" } else { "1.000" });
    response_order["signed_limit_price"] = Value::Null;
    let mut trade = trade_json_with_label(
        "response-fill-1",
        "ord-response",
        "ETH-PERP",
        client_order_id.as_str(),
    );
    trade["trade_amount"] = json!(if partial_cancel { "0.500" } else { "1.000" });
    *ws_state.order_reply.lock().await =
        Some(json!({"result": {"order": response_order, "trades": [trade.clone()]}}));

    if notification_first {
        *ws_state.order_notification_before_reply.lock().await = Some(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.trades"),
            &json!([trade.clone()]),
        ));
    }

    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let mut order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3510.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let submitted_at = get_atomic_clock_realtime().get_time_ns();
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let mut kinds = Vec::new();

    for _ in 0..if partial_cancel { 4 } else { 3 } {
        let event = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(_)),
            "submit lifecycle",
        )
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        if !notification_first && let OrderEventAny::Accepted(accepted) = &event {
            assert_eq!(
                accepted.ts_event,
                UnixNanos::from(1_700_000_000_000_000_000_u64)
            );
            assert!(accepted.ts_init >= submitted_at);
        }

        kinds.push(event.event_type());
        order.apply(event).unwrap();
    }

    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([trade]),
    ));
    let mut expected = vec![
        OrderEventType::Submitted,
        OrderEventType::Accepted,
        OrderEventType::Filled,
    ];

    if partial_cancel {
        expected.push(OrderEventType::Canceled);
    }

    assert_eq!(kinds, expected);
    assert_eq!(
        order.status(),
        if partial_cancel {
            OrderStatus::Canceled
        } else {
            OrderStatus::Filled
        }
    );
    assert_eq!(
        order.filled_qty(),
        Quantity::from(if partial_cancel { "0.500" } else { "1.000" })
    );
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from("ord-response"))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 1);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::trade_stream(false)]
#[case::submit_response(true)]
#[tokio::test]
async fn test_canceled_partial_ioc_late_fill_reaches_execution_engine(#[case] response_fill: bool) {
    let ws_state = WsState::default();
    let cid = ClientOrderId::from("STRAT-PARTIAL-IOC");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let mut canceled = order_json_with(
        "ord-partial-ioc",
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "cancelled",
    );
    canceled["filled_amount"] = json!("0.500");
    canceled["time_in_force"] = json!("ioc");
    let mut trade = trade_json_with_label(
        "partial-ioc-fill",
        "ord-partial-ioc",
        "ETH-PERP",
        cid.as_str(),
    );
    trade["trade_amount"] = json!("0.500");
    *ws_state.order_notification_before_reply.lock().await = Some(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([canceled.clone()]),
    ));
    *ws_state.order_reply.lock().await = Some(json!({"result": {
        "order": canceled.clone(),
        "trades": if response_fill { vec![trade.clone()] } else { vec![] },
    }}));
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    let native: DeriveInstrument = serde_json::from_value(sample_instrument_json()).unwrap();
    let instrument = parse_derive_instrument_any(&native, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.cache.borrow_mut().add_instrument(instrument).unwrap();
    tc.client.connect().await.unwrap();
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial account state",
    )
    .await;
    let order = build_limit_order_with_time_in_force(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3510.00"),
        Quantity::from("1.000"),
        TimeInForce::Ioc,
        false,
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let mut events = Vec::new();

    for index in 0..4 {
        let event = drain_until(
            &mut tc.rx,
            |e| {
                matches!(
                    e,
                    ExecutionEvent::Order(_) | ExecutionEvent::Report(ExecutionReport::Fill(_))
                )
            },
            "cancellation-first IOC lifecycle",
        )
        .await;

        let ExecutionEvent::Order(event) = event else {
            panic!("A tracked partial IOC fill must not reach reconciliation");
        };

        events.push(event);

        if index == 2 && !response_fill {
            ws_state.push_notification(make_subscription_frame(
                &format!("{TEST_SUBACCOUNT}.trades"),
                &json!([trade.clone()]),
            ));
        }
    }

    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([canceled]),
    ));
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([trade]),
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client.disconnect().await.unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, tc.cache.clone(), None);
    engine.register_client(Box::new(tc.client)).unwrap();
    for event in &events {
        engine.process(event);
    }

    let kinds: Vec<_> = events.iter().map(OrderEventAny::event_type).collect();
    assert_eq!(
        kinds,
        vec![
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::Canceled,
            OrderEventType::Filled
        ]
    );

    let OrderEventAny::Filled(fill) = events.last().unwrap() else {
        unreachable!()
    };

    assert_eq!(fill.client_order_id, cid);
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(fill.strategy_id, StrategyId::from("S-1"));
    assert_eq!(fill.venue_order_id.as_str(), "ord-partial-ioc");
    assert_eq!(fill.trade_id.as_str(), "partial-ioc-fill");
    assert_eq!(fill.order_side, OrderSide::Buy);
    assert_eq!(fill.order_type, OrderType::Limit);
    assert_eq!(fill.last_qty, Quantity::from("0.500"));
    assert_eq!(fill.last_px, Price::from("3505.00"));
    assert_eq!(fill.currency, Currency::USDC());
    assert_eq!(fill.commission, Some(Money::from("0.5 USDC")));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert!(!fill.reconciliation);
    let cache = tc.cache.borrow();
    let order = cache.order(&cid).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.quantity(), Quantity::from("1.000"));
    assert_eq!(order.filled_qty(), Quantity::from("0.500"));
    assert_eq!(order.leaves_qty(), Quantity::from("0.500"));
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Long);
    assert_eq!(positions[0].quantity, Quantity::from("0.500"));
    assert_eq!(positions[0].commissions(), vec![Money::from("0.5 USDC")]);
}

struct StallingProxy {
    addr: SocketAddr,
    stalled: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
}

// Relays one WebSocket connection and stops reading client bytes once they pass `limit`
async fn start_stalling_proxy(upstream: SocketAddr, limit: usize) -> StallingProxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stalled_tx, stalled) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        let (client, _) = listener.accept().await.unwrap();
        let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
        let (mut client_rx, mut client_tx) = client.into_split();
        let (mut server_rx, mut server_tx) = server.into_split();
        tokio::spawn(async move { tokio::io::copy(&mut server_rx, &mut client_tx).await });

        let mut head = (&mut client_rx).take(limit as u64);
        tokio::io::copy(&mut head, &mut server_tx).await.unwrap();
        stalled_tx.send(()).unwrap();
        release_rx.await.unwrap();
        let _ = tokio::io::copy(&mut client_rx, &mut server_tx).await;
    });

    StallingProxy {
        addr,
        stalled,
        release,
    }
}

#[rstest]
#[tokio::test]
async fn test_timeout_behind_blocked_write_denies_only_unsent_commands() {
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let modified_id = ClientOrderId::from("STRAT-MODIFIED");
    let canceled_id = ClientOrderId::from("STRAT-CANCELED");
    let queued_id = ClientOrderId::from("STRAT-QUEUED");
    // Exceeds the loopback socket buffers, so its write cannot finish while the proxy stalls
    let blocking_id = ClientOrderId::from("B".repeat(12 * 1024 * 1024));

    let ws_state = WsState::default();
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let proxy = start_stalling_proxy(ws_addr, 64 * 1024).await;
    let rest_state = RestState {
        get_order_responses: ws_state.native_orders.clone(),
        ..Default::default()
    };
    let mut tc = build_client_with_config(rest_state, WsState::default(), None, |mut config| {
        config.base_url_ws = Some(ws_url(proxy.addr).into());
        config.ws_timeout_secs = Some(1);
        config.max_matching_requests_per_second = Some(100);
        config.max_per_instrument_matching_requests_per_second = Some(100);
        config
    })
    .await;
    tc.client.connect().await.unwrap();

    let submit = |client_order_id| {
        let order = build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        );
        tc.cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        tc.client.submit_order(submit_cmd(&order)).unwrap();
    };

    let modify = || {
        let command = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            modified_id,
            Some(VenueOrderId::from("ord-modified")),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        tc.client.modify_order(command).unwrap();
    };

    let cancel = |client_order_id, venue_order_id| {
        let command = CancelOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from(venue_order_id)),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        tc.client.cancel_order(command).unwrap();
    };

    for (client_order_id, venue_order_id) in
        [(modified_id, "ord-modified"), (canceled_id, "ord-canceled")]
    {
        let order = order_json_with(
            venue_order_id,
            client_order_id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "open",
        );
        *ws_state.order_reply.lock().await =
            Some(json!({"result": {"order": order, "trades": []}}));
        submit(client_order_id);
        let _ = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "live order accepted",
        )
        .await;
    }

    submit(blocking_id);
    tokio::time::timeout(Duration::from_secs(5), proxy.stalled)
        .await
        .unwrap()
        .unwrap();
    submit(queued_id);
    modify();
    cancel(canceled_id, "ord-canceled");

    let mut failures = Vec::new();

    while failures.len() < 3 {
        let event = drain_until(
            &mut tc.rx,
            |e| {
                matches!(e, ExecutionEvent::Order(event) if !matches!(event, OrderEventAny::Submitted(_)))
            },
            "local failure",
        )
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        failures.push((
            event.client_order_id(),
            event.event_type(),
            event.message().map(|reason| reason.to_string()),
        ));
    }

    failures.sort_by_key(|(id, _, _)| *id);
    proxy.release.send(()).unwrap();

    // Commands that share the ordered connection arrive after anything written before them
    modify();
    let updated = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "later modify applied",
    )
    .await;
    cancel(modified_id, "ord-replaced-1");
    wait_until(
        || async { !ws_state.cancelled_orders.lock().await.is_empty() },
        "later cancel written",
    )
    .await;

    let reason = Some("Order request timed out before dispatch".to_string());
    assert_eq!(
        failures,
        [
            (canceled_id, OrderEventType::CancelDenied, reason.clone()),
            (modified_id, OrderEventType::ModifyDenied, reason.clone()),
            (queued_id, OrderEventType::Rejected, reason),
        ]
    );
    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = updated else {
        panic!("expected the later modify to apply, was {updated:?}");
    };

    assert_eq!(updated.client_order_id, modified_id);
    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from("ord-replaced-1"))
    );

    let submitted = ws_state.submitted_orders.lock().await;
    let labels: Vec<_> = submitted
        .iter()
        .map(|body| ClientOrderId::from(body["label"].as_str().unwrap()))
        .collect();
    assert_eq!(labels.len(), 3);
    assert!(labels == [modified_id, canceled_id, blocking_id]);
    let replaced = ws_state.replace_orders.lock().await;
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0]["order_id_to_cancel"], "ord-modified");
    let canceled = ws_state.cancelled_orders.lock().await;
    assert_eq!(canceled.len(), 1);
    assert_eq!(canceled[0]["order_id"], "ord-replaced-1");
    assert_eq!(ws_state.request_methods.lock().await.len(), 1);
}

#[rstest]
#[case(OrderType::Limit, false)]
#[case(OrderType::StopMarket, false)]
#[case(OrderType::Limit, true)]
#[tokio::test]
async fn test_write_timeout_retains_identity_for_late_private_fill(
    #[case] order_type: OrderType,
    #[case] replace: bool,
) {
    let client_order_id = ClientOrderId::from("STRAT-TIMEOUT");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let ws_state = WsState::default();
    let rest_state = RestState::default();
    *ws_state.order_reply.lock().await = Some(
        json!({"result": {"order": order_json_with("ord-original", client_order_id.as_str(), "buy", "ETH-PERP", 1_700_000_001_000, "open"), "trades": []}}),
    );

    let mut tc =
        build_client_with_config(rest_state.clone(), ws_state.clone(), None, |mut config| {
            config.ws_timeout_secs = Some(1);
            config
        })
        .await;

    tc.client.connect().await.unwrap();
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Account(_)),
        "initial account",
    )
    .await;

    let order = if order_type == OrderType::StopMarket {
        build_stop_market_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3600.00"),
            Quantity::from("1.000"),
        )
    } else {
        build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        )
    };

    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if replace {
        tc.client.submit_order(submit_cmd(&order)).unwrap();
        let _ = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
            "original accepted",
        )
        .await;
    }

    *ws_state.write_reply_delay.lock().await = Duration::from_millis(1600);

    if replace {
        tc.client
            .modify_order(ModifyOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("DERIVE")),
                StrategyId::from("S-1"),
                instrument_id,
                client_order_id,
                Some(VenueOrderId::from("ord-original")),
                Some(Quantity::from("2.000")),
                Some(Price::from("3505.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else {
        tc.client.submit_order(submit_cmd(&order)).unwrap();
        let _ = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
            "submitted",
        )
        .await;
    }

    let writes = match (replace, order_type) {
        (true, _) => ws_state.replace_orders.clone(),
        (false, OrderType::StopMarket) => ws_state.submitted_trigger_orders.clone(),
        _ => ws_state.submitted_orders.clone(),
    };

    wait_until(
        || {
            let writes = writes.clone();
            async move { !writes.lock().await.is_empty() }
        },
        "write posted",
    )
    .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(1250), tc.rx.recv())
            .await
            .is_err()
    );

    if replace {
        ws_state.push_notification(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.orders"),
            &json!([order_json_with(
                "ord-original",
                client_order_id.as_str(),
                "buy",
                "ETH-PERP",
                1_700_000_003_000,
                "cancelled"
            )]),
        ));
    }

    let venue_order_id = if replace {
        "ord-replacement-late"
    } else {
        "ord-submit-late"
    };

    if !replace {
        let mut orders = json!([order_json_with(
            venue_order_id,
            client_order_id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_004_000,
            "filled",
        )]);
        orders[0]["filled_amount"] = json!("1.000");
        correlate_with_submit(&ws_state, &mut orders).await;
        rest_state
            .get_order_responses
            .lock()
            .await
            .insert(venue_order_id.to_string(), orders[0].clone());
    }

    let trade = trade_json_with_label(
        "timeout-fill-1",
        venue_order_id,
        "ETH-PERP",
        client_order_id.as_str(),
    );
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([trade]),
    ));

    if replace {
        let orders_channel = format!("{TEST_SUBACCOUNT}.orders");
        ws_state.push_notification(make_subscription_frame(
            &orders_channel,
            &json!([order_json_with(
                "late-authority-barrier",
                "EXTERNAL-LATE",
                "buy",
                "ETH-PERP",
                1_700_000_004_000,
                "open"
            ),]),
        ));

        let barrier = drain_until(
            &mut tc.rx,
            |event| {
                matches!(
                    event,
                    ExecutionEvent::Order(_) | ExecutionEvent::Report(ExecutionReport::Order(_))
                )
            },
            "trade remains deferred before native successor authority",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(barrier)) = barrier else {
            panic!("trade alone cannot authorize a replacement binding: {barrier:?}");
        };

        assert_eq!(
            barrier.venue_order_id,
            VenueOrderId::from("late-authority-barrier")
        );
        let mut successor = order_json_with(
            venue_order_id,
            client_order_id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_004_001,
            "open",
        );
        successor["amount"] = json!("2.000");
        successor["replaced_order_id"] = json!("ord-original");
        successor["nonce"] = ws_state.replace_orders.lock().await[0]["nonce"].clone();
        ws_state.push_notification(make_subscription_frame(
            &orders_channel,
            &json!([successor]),
        ));
    }

    let first = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "late tracked update",
    )
    .await;

    match (replace, first) {
        (true, ExecutionEvent::Order(OrderEventAny::Updated(updated))) => {
            assert_eq!(
                updated.venue_order_id,
                Some(VenueOrderId::from(venue_order_id))
            );
            assert_eq!(updated.quantity, Quantity::from("2.000"));
            assert_eq!(updated.price, Some(Price::from("3505.00")));
        }
        (false, ExecutionEvent::Order(OrderEventAny::Accepted(accepted))) => {
            assert_eq!(accepted.venue_order_id, VenueOrderId::from(venue_order_id));
            assert_eq!(accepted.client_order_id, client_order_id);
        }
        (replace, event) => {
            panic!("expected matching late write acknowledgement (replace={replace}): {event:?}")
        }
    }

    let fill = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "late tracked fill",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = fill else {
        panic!("expected fill: {fill:?}")
    };

    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.venue_order_id, VenueOrderId::from(venue_order_id));
    assert_eq!(fill.order_type, order_type);
    assert_eq!(fill.trade_id, TradeId::from("timeout-fill-1"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(fill.last_px, Price::from("3505.00"));
    assert_eq!(
        ws_state.replace_orders.lock().await.len(),
        usize::from(replace)
    );
    assert_eq!(
        ws_state.submitted_trigger_orders.lock().await.len(),
        usize::from(order_type == OrderType::StopMarket)
    );
    assert_eq!(
        ws_state.submitted_orders.lock().await.len(),
        usize::from(order_type == OrderType::Limit)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(150), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case(OrderType::Limit)]
#[case(OrderType::StopMarket)]
#[tokio::test]
async fn test_submit_private_rejection_before_response_emits_once(
    #[case] order_type: OrderType,
    #[values(false, true)] formatted_reason: bool,
) {
    let client_order_id = ClientOrderId::from("STRAT-EARLY-REJECT");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let ws_state = WsState::default();
    let error = json!({"error": {"code": 11040, "message": "post only rejected"}});
    *ws_state.order_reply.lock().await = Some(error.clone());
    *ws_state.trigger_order_reply.lock().await = Some(error);
    let mut notification = order_json_with(
        "ord-rejected",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "rejected",
    );

    if formatted_reason {
        notification["trigger_reject_message"] =
            json!(format!("  <p>risk\t limit</p>\0 \n{}", "x".repeat(400)));
    }

    *ws_state.order_notification_before_reply.lock().await = Some(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([notification]),
    ));
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();

    let order = if order_type == OrderType::StopMarket {
        build_stop_market_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3600.00"),
            Quantity::from("1.000"),
        )
    } else {
        build_limit_order(
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        )
    };

    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let _ = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
        "submitted",
    )
    .await;
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "single rejection",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = event else {
        panic!("expected rejection: {event:?}")
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(rejected.instrument_id, instrument_id);
    assert_eq!(rejected.strategy_id, StrategyId::from("S-1"));

    let expected = if formatted_reason {
        format!("risk limit {}", "x".repeat(245))
    } else {
        "Order rejected by Derive".to_string()
    };

    assert_eq!(rejected.reason, Ustr::from(&expected));
    assert_eq!(rejected.trader_id, TraderId::from("TRADER-001"));
    assert_eq!(rejected.account_id, AccountId::from("DERIVE-001"));
    assert_eq!(
        rejected.ts_event,
        UnixNanos::from(1_700_000_001_000_000_000)
    );
    assert!(!rejected.reconciliation);
    assert!(!rejected.due_post_only);
    assert_eq!(rejected.causation_id, None);
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case(OrderType::Limit, TimeInForce::Gtc)]
#[case(OrderType::StopLimit, TimeInForce::Gtc)]
#[case(OrderType::LimitIfTouched, TimeInForce::Gtc)]
#[tokio::test]
async fn test_submit_resting_reduce_only_limit_is_denied_locally(
    #[case] order_type: OrderType,
    #[case] time_in_force: TimeInForce,
) {
    let ws_state = WsState::default();
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(StrategyId::from("S-1"))
        .instrument_id(InstrumentId::from("ETH-PERP.DERIVE"))
        .client_order_id(ClientOrderId::from("STRAT-RESTING-REDUCE"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3500.00"))
        .time_in_force(time_in_force)
        .reduce_only(true);

    if order_type != OrderType::Limit {
        builder
            .trigger_price(Price::from("3600.00"))
            .trigger_type(TriggerType::MarkPrice);
    }

    let order = builder.build();
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "local denial",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("expected denial: {event:?}")
    };

    assert_eq!(denied.client_order_id, order.client_order_id());
    assert_eq!(
        denied.reason,
        Ustr::from(
            "VALIDATION_FAILED: reduce-only Derive limit orders require IOC or FOK time-in-force"
        )
    );
    assert_eq!(ws_state.submitted_orders.lock().await.len(), 0);
    assert_eq!(ws_state.submitted_trigger_orders.lock().await.len(), 0);
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_replace_does_not_hide_original_expiry() {
    let ws_state = WsState::default();
    let client_order_id = ClientOrderId::from("STRAT-REPLACE-EXPIRE");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let original = order_json_with(
        "ord-expiring",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    *ws_state.order_reply.lock().await =
        Some(json!({"result": {"order": original.clone(), "trades": []}}));
    *ws_state.replace_reply.lock().await =
        Some(json!({"error": {"code": -32603, "message": "Internal venue error"}}));
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let mut order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    tc.cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    tc.client.submit_order(submit_cmd(&order)).unwrap();

    for expected in [OrderEventType::Submitted, OrderEventType::Accepted] {
        let event = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(_)),
            "original lifecycle",
        )
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!()
        };

        assert_eq!(event.event_type(), expected);
        order.apply(event).unwrap();
    }

    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("ord-expiring")),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.replace_orders.lock().await.is_empty() }
        },
        "replace posted",
    )
    .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(200), tc.rx.recv())
            .await
            .is_err()
    );
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([original]),
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), tc.rx.recv())
            .await
            .is_err()
    );
    let expired = order_json_with(
        "ord-expiring",
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_003_000,
        "expired",
    );
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([expired]),
    ));
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "original expiry",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Expired(expired)) = event else {
        panic!("expected expiry: {event:?}")
    };

    assert_eq!(expired.client_order_id, client_order_id);
    assert_eq!(
        expired.venue_order_id,
        Some(VenueOrderId::from("ord-expiring"))
    );
    assert_eq!(expired.instrument_id, instrument_id);
    assert_eq!(expired.strategy_id, StrategyId::from("S-1"));
    assert_eq!(expired.account_id, Some(AccountId::from("DERIVE-001")));
    assert_eq!(expired.ts_event, UnixNanos::from(1_700_000_003_000_000_000));
    order.apply(OrderEventAny::Expired(expired)).unwrap();
    assert_eq!(order.status(), OrderStatus::Expired);
    assert_eq!(order.quantity(), Quantity::from("1.000"));
    assert_eq!(order.price(), Some(Price::from("3500.00")));
    assert_eq!(ws_state.replace_orders.lock().await.len(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case(" ")]
#[case("external-\u{03bb}")]
#[tokio::test]
async fn test_ws_identity_errors_preserve_later_order_and_fill_reports(#[case] label: &str) {
    let ws_state = WsState::default();
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");
    drain_initial_account_state(&mut tc).await;
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.subscribe_frames.lock().await.is_empty() }
        },
        "subscribe acknowledged",
    )
    .await;

    let orders = json!([
        order_json_with(
            " ",
            "BAD-ORDER",
            "buy",
            "ETH-PERP",
            1_700_000_001_000,
            "open"
        ),
        order_json_with(
            "ord-label-omitted",
            label,
            "sell",
            "ETH-PERP",
            1_700_000_002_000,
            "open"
        ),
        order_json_with(
            "ord-valid-after",
            "VALID-AFTER",
            "buy",
            "ETH-PERP",
            1_700_000_003_000,
            "open"
        ),
    ]);
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &orders,
    ));

    for (order_id, expected_label, side) in [
        ("ord-label-omitted", None, OrderSide::Sell),
        (
            "ord-valid-after",
            Some(ClientOrderId::from("VALID-AFTER")),
            OrderSide::Buy,
        ),
    ] {
        let event = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Report(_)),
            "order report",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("expected order report, was {event:?}");
        };

        assert_eq!(report.account_id, AccountId::from("DERIVE-001"));
        assert_eq!(report.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
        assert_eq!(report.venue_order_id, VenueOrderId::from(order_id));
        assert_eq!(report.client_order_id, expected_label);
        assert_eq!(report.order_side, Some(side));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.quantity.as_decimal(), dec!(1));
        assert_eq!(report.filled_qty.as_decimal(), dec!(0));
        assert_eq!(report.price.unwrap().as_decimal(), dec!(3500));
    }

    let trades = json!([
        trade_json_with_label(" ", "ord-bad-trade", "ETH-PERP", "BAD-TRADE"),
        trade_json_with_label(
            "trade-bad-order",
            "external-\u{03bb}",
            "ETH-PERP",
            "BAD-TRADE"
        ),
        trade_json_with_label(
            "trade-label-omitted",
            "ord-label-omitted",
            "ETH-PERP",
            label
        ),
        trade_json_with_label(
            "trade-valid-after",
            "ord-valid-after",
            "ETH-PERP",
            "VALID-AFTER"
        ),
    ]);
    let channel = format!("{TEST_SUBACCOUNT}.trades");
    ws_state.push_notification(make_subscription_frame(&channel, &trades));

    for (trade_id, order_id, expected_label) in [
        ("trade-label-omitted", "ord-label-omitted", None),
        (
            "trade-valid-after",
            "ord-valid-after",
            Some(ClientOrderId::from("VALID-AFTER")),
        ),
    ] {
        let event = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Report(_)),
            "fill report",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event else {
            panic!("expected fill report, was {event:?}");
        };

        assert_eq!(report.account_id, AccountId::from("DERIVE-001"));
        assert_eq!(report.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
        assert_eq!(report.trade_id, TradeId::from(trade_id));
        assert_eq!(report.venue_order_id, VenueOrderId::from(order_id));
        assert_eq!(report.client_order_id, expected_label);
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.last_qty.as_decimal(), dec!(1));
        assert_eq!(report.last_px.as_decimal(), dec!(3505));
        assert_eq!(report.commission.as_decimal(), dec!(0.5));
        assert_eq!(report.commission.currency, Currency::USDC());
    }

    ws_state.push_notification(make_subscription_frame(&channel, &trades));
    ws_state.push_notification(make_subscription_frame(
        &channel,
        &json!([trade_json_with_label(
            "trade-later-frame",
            "ord-later-frame",
            "ETH-PERP",
            "LATER-FRAME"
        )]),
    ));
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Report(_)),
        "later frame fill",
    )
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event else {
        panic!("expected fill report, was {event:?}");
    };

    assert_eq!(report.trade_id, TradeId::from("trade-later-frame"));
    assert_eq!(report.venue_order_id, VenueOrderId::from("ord-later-frame"));
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("LATER-FRAME"))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client
        .disconnect()
        .await
        .expect("no task or dispatcher panic");
}

#[rstest]
#[tokio::test]
async fn test_private_history_identity_errors_preserve_valid_rows_and_pages() {
    let rest_state = RestState::default();
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.order_history_pages.lock().await = vec![
        json!({
            "orders": [
                order_json_with("external-\u{03bb}", "BAD-ORDER", "buy", "ETH-PERP", 1_700_000_001_000, "cancelled"),
                order_json_with("ord-history-1", " ", "sell", "ETH-PERP", 1_700_000_002_000, "open"),
            ],
            "pagination": {"count": 3, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT,
        }),
        json!({
            "orders": [order_json_with("ord-history-2", "HISTORY-2", "buy", "ETH-PERP", 1_700_000_003_000, "open")],
            "pagination": {"count": 3, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT,
        }),
    ];
    *rest_state.trade_history_pages.lock().await = vec![
        json!({
            "trades": [
                trade_json_with_label("external-\u{03bb}", "ord-bad", "ETH-PERP", "BAD"),
                trade_json_with_label("trade-bad-order", " ", "ETH-PERP", "BAD"),
                trade_json_with_label("trade-history-1", "ord-history-1", "ETH-PERP", "external-\u{03bb}"),
            ],
            "pagination": {"count": 4, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT,
        }),
        json!({
            "trades": [trade_json_with_label("trade-history-2", "ord-history-2", "ETH-PERP", "HISTORY-2")],
            "pagination": {"count": 4, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT,
        }),
    ];
    let mut tc = build_report_client(rest_state.clone(), WsState::default()).await;
    tc.client.connect().await.expect("connect");
    let mass = tc
        .client
        .generate_mass_status(Some(10))
        .await
        .expect("mass status preserves valid rows")
        .unwrap();
    assert!(!mass.reports_complete());
    let orders: Vec<_> = mass.order_reports().values().cloned().collect();
    let fills: Vec<_> = mass.fill_reports().values().flatten().cloned().collect();
    assert_eq!(orders.len(), 2);
    assert_eq!(fills.len(), 2);

    for (index, label) in [None, Some(ClientOrderId::from("HISTORY-2"))]
        .into_iter()
        .enumerate()
    {
        let expected_order_id = VenueOrderId::from(format!("ord-history-{}", index + 1));
        assert_eq!(orders[index].venue_order_id, expected_order_id);
        assert_eq!(orders[index].client_order_id, label);
        assert_eq!(orders[index].quantity.as_decimal(), dec!(1));
        assert_eq!(orders[index].filled_qty.as_decimal(), dec!(0));
        assert_eq!(fills[index].venue_order_id, expected_order_id);
        assert_eq!(
            fills[index].trade_id,
            TradeId::from(format!("trade-history-{}", index + 1))
        );
        assert_eq!(fills[index].client_order_id, label);
        assert_eq!(fills[index].last_qty.as_decimal(), dec!(1));
        assert_eq!(fills[index].last_px.as_decimal(), dec!(3505));
        assert_eq!(fills[index].commission.as_decimal(), dec!(0.5));
        assert_eq!(fills[index].commission.currency, Currency::USDC());
    }

    assert_eq!(rest_state.order_history_calls.lock().await.len(), 2);
    assert_eq!(rest_state.trade_history_calls.lock().await.len(), 2);
    tc.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("blank_id")]
#[case("unicode_id")]
#[case("account")]
#[case("instrument")]
#[case("label")]
#[case("different_id")]
#[tokio::test]
async fn test_cancel_trigger_invalid_response_identity_retains_identity_for_private_cancel(
    #[case] invalid_field: &str,
) {
    let ws_state = WsState::default();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-CANCEL-BAD-ID");
    let venue_order_id = VenueOrderId::from("trig-mock-1");
    let mut response = trigger_order_json_with(
        venue_order_id.as_str(),
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "market",
        "cancelled",
        "3500",
        "3400",
        "mark",
        "stoploss",
    );

    match invalid_field {
        "blank_id" => response["order_id"] = json!(" "),
        "unicode_id" => response["order_id"] = json!("external-\u{03bb}"),
        "account" => response["subaccount_id"] = json!(TEST_SUBACCOUNT + 1),
        "instrument" => response["instrument_name"] = json!("BTC-PERP"),
        "label" => response["label"] = json!("FOREIGN-LABEL"),
        "different_id" => response["order_id"] = json!("different-native-order"),
        _ => unreachable!(),
    }

    *ws_state.cancel_trigger_reply.lock().await = Some(json!({"result": response}));
    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");
    wait_for_private_subscription(&ws_state).await;
    drain_initial_account_state(&mut tc).await;
    let order = build_stop_market_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3400.00"),
        Quantity::from("1.000"),
    );
    submit_cached_order(&tc, &order);
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "trigger accepted",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        panic!("expected acceptance, was {event:?}");
    };

    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(accepted.venue_order_id, venue_order_id);
    tc.client
        .cancel_order(CancelOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .expect("cancel admitted");
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.cancelled_trigger_orders.lock().await.is_empty() }
        },
        "trigger cancel posted",
    )
    .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(300), tc.rx.recv())
            .await
            .is_err(),
        "invalid cancellation identity must not emit a completion or rejection"
    );
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([trigger_order_json_with(
            venue_order_id.as_str(),
            client_order_id.as_str(),
            "buy",
            "ETH-PERP",
            1_700_000_003_000,
            "market",
            "cancelled",
            "3500",
            "3400",
            "mark",
            "stoploss"
        )]),
    ));
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "native cancellation",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event else {
        panic!("expected tracked cancellation, was {event:?}");
    };

    assert_eq!(canceled.client_order_id, client_order_id);
    assert_eq!(canceled.instrument_id, instrument_id);
    assert_eq!(canceled.venue_order_id, Some(venue_order_id));
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client
        .disconnect()
        .await
        .expect("malformed cancellation must not panic its task");
}

#[rstest]
#[case("nonce")]
#[case("nonce_missing")]
#[case("nonce_malformed")]
#[case("blank_id")]
#[case("unicode_id")]
#[case("account")]
#[case("instrument")]
#[case("cancelled_account")]
#[case("cancelled_instrument")]
#[case("cancelled_label")]
#[case("successful_cancelled_account")]
#[case("successful_cancelled_instrument")]
#[case("successful_cancelled_label")]
#[tokio::test]
async fn test_replace_invalid_response_identity_retains_pending_modify_for_private_update(
    #[case] invalid_field: &str,
) {
    let ws_state = WsState::default();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_order_id = ClientOrderId::from("STRAT-REPLACE-BAD-ID");
    let old_venue_order_id = VenueOrderId::from("ord-before-invalid");
    let new_venue_order_id = VenueOrderId::from("ord-after-invalid");
    *ws_state.order_reply.lock().await = Some(json!({"result": {"order": order_json_with(
        old_venue_order_id.as_str(), client_order_id.as_str(), "buy", "ETH-PERP", 1_700_000_001_000, "open"
    )}}));
    let mut replacement = order_json_with(
        new_venue_order_id.as_str(),
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    let mut cancelled = order_json_with(
        old_venue_order_id.as_str(),
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "cancelled",
    );

    match invalid_field {
        "nonce" => replacement["nonce"] = json!("987"),
        "nonce_missing" => {
            replacement.as_object_mut().unwrap().remove("nonce");
        }
        "nonce_malformed" => replacement["nonce"] = json!("invalid-nonce"),
        "blank_id" => replacement["order_id"] = json!(" "),
        "unicode_id" => replacement["order_id"] = json!("external-\u{03bb}"),
        "account" => replacement["subaccount_id"] = json!(TEST_SUBACCOUNT + 1),
        "instrument" => replacement["instrument_name"] = json!("BTC-PERP"),
        "cancelled_account" | "successful_cancelled_account" => {
            cancelled["subaccount_id"] = json!(TEST_SUBACCOUNT + 1);
        }
        "cancelled_instrument" | "successful_cancelled_instrument" => {
            cancelled["instrument_name"] = json!("BTC-PERP");
        }
        "cancelled_label" | "successful_cancelled_label" => {
            cancelled["label"] = json!("FOREIGN-LABEL");
        }
        _ => unreachable!(),
    }

    *ws_state.replace_reply.lock().await = Some(if invalid_field.starts_with("cancelled_") {
        json!({"result": {"cancelled_order": cancelled, "create_order_error": {"code": 11008, "message": "Post only order would cross"}}})
    } else {
        json!({"result": {"order": replacement, "cancelled_order": cancelled}})
    });

    let mut tc = build_client(RestState::default(), ws_state.clone()).await;
    tc.client.connect().await.expect("connect");
    wait_for_private_subscription(&ws_state).await;
    drain_initial_account_state(&mut tc).await;
    let order = build_limit_order(
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    submit_cached_order(&tc, &order);
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "original order accepted",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        panic!("expected acceptance, was {event:?}");
    };

    assert_eq!(accepted.venue_order_id, old_venue_order_id);
    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            client_order_id,
            Some(old_venue_order_id),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .expect("modify admitted");
    wait_until(
        || {
            let state = ws_state.clone();
            async move { !state.replace_orders.lock().await.is_empty() }
        },
        "replace posted",
    )
    .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(300), tc.rx.recv())
            .await
            .is_err(),
        "invalid replacement identity must not emit a completion or rejection"
    );
    let mut replacement = order_json_with(
        new_venue_order_id.as_str(),
        client_order_id.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_003_000,
        "open",
    );
    replacement["amount"] = json!("2.000");
    replacement["limit_price"] = json!("3505.00");
    replacement["replaced_order_id"] = json!(old_venue_order_id.as_str());
    replacement["nonce"] = ws_state.replace_orders.lock().await[0]["nonce"].clone();
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.orders"),
        &json!([replacement]),
    ));
    let event = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(_)),
        "native replacement",
    )
    .await;

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event else {
        panic!("expected tracked update, was {event:?}");
    };

    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.instrument_id, instrument_id);
    assert_eq!(updated.venue_order_id, Some(new_venue_order_id));
    assert_eq!(updated.quantity, Quantity::from("2.000"));
    assert_eq!(updated.price, Some(Price::from("3505.00")));
    assert!(
        tokio::time::timeout(Duration::from_millis(250), tc.rx.recv())
            .await
            .is_err()
    );
    tc.client
        .disconnect()
        .await
        .expect("malformed replacement must not panic its task");
}

#[rstest]
#[case::direct_label(0)]
#[case::direct_old_id(1)]
#[case::bulk_history(2)]
#[case::fill_history(3)]
#[case::mass_status(4)]
#[case::direct_missing_label(5)]
#[case::unparsable_history_child(6)]
#[case::cancel_unresolved(7)]
#[case::modify_unresolved(8)]
#[case::cancel_all_unresolved(9)]
#[case::batch_cancel_unresolved(10)]
#[case::restored_pending_without_child(11)]
#[case::restored_pending_before_old_expiry(12)]
#[tokio::test]
async fn test_reports_defer_unproved_tracked_replacement_binding(#[case] operation: u8) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let cid = ClientOrderId::from("COLD-BINDING");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let old_id = VenueOrderId::from("cold-old");
    let old = order_json_with(
        old_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "cancelled",
    );
    let child = order_json_with(
        "cold-unproved-child",
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [child.clone()], "subaccount_id": TEST_SUBACCOUNT});
    let mut terminal_child = child.clone();
    terminal_child["order_status"] = json!("filled");
    terminal_child["filled_amount"] = json!("1");
    *rest_state.order_history_response.lock().await = json!({"orders": [old.clone(), terminal_child], "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    rest_state
        .get_order_responses
        .lock()
        .await
        .insert(old_id.to_string(), old);
    *rest_state.trade_history_response.lock().await = json!({"trades": [trade_json_with_label("cold-child-trade", "cold-unproved-child", "ETH-PERP", cid.as_str())], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});

    if operation == 5 {
        let mut unlabeled = order_json_with(
            "cold-unproved-child",
            "",
            "buy",
            "ETH-PERP",
            1_700_000_002_000,
            "open",
        );
        unlabeled["label"] = json!("");
        rest_state
            .get_order_responses
            .lock()
            .await
            .insert("cold-unproved-child".to_string(), unlabeled);
    }

    if operation == 6 {
        *rest_state.open_orders_response.lock().await =
            json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
        let mut history = rest_state.order_history_response.lock().await;
        history["orders"][1]["order_status"] = json!("future-unknown-status");
    }

    let mut tc = build_report_client(rest_state.clone(), ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    let mut restored = accepted_order(
        build_limit_order(
            instrument_id,
            cid,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        old_id,
        AccountId::from("DERIVE-001"),
    );

    if operation >= 11 {
        restored
            .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                restored.trader_id(),
                restored.strategy_id(),
                instrument_id,
                cid,
                restored.account_id(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                Some(old_id),
                None,
                None,
            )))
            .unwrap();
        *rest_state.open_orders_response.lock().await =
            json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
        *rest_state.order_history_response.lock().await = json!({"orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT});
        *rest_state.trade_history_response.lock().await = json!({"trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT});
    }

    add_order_to_cache(&tc.cache, restored, Some(ClientId::from("DERIVE")));
    tc.client.start().unwrap();
    let result = match operation {
        0 | 1 | 5 => tc
            .client
            .generate_order_status_report(&GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(instrument_id),
                Some(cid),
                (operation == 1).then_some(old_id).or_else(|| {
                    (operation == 5).then_some(VenueOrderId::from("cold-unproved-child"))
                }),
                None,
                None,
                None,
            ))
            .await
            .map(|_| ()),
        2 | 6 => tc
            .client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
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
            .map(|_| ()),
        3 => tc
            .client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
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
            .map(|_| ()),
        4 | 7..=12 => tc.client.generate_mass_status(None).await.map(|_| ()),
        _ => unreachable!(),
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        "unresolved Derive venue binding for COLD-BINDING"
    );
    *rest_state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.trigger_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.order_history_response.lock().await = json!({"orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT});
    *rest_state.trade_history_response.lock().await = json!({"trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT});
    let error = tc
        .client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            Some(cid),
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for COLD-BINDING"
    );
    let error = tc.client.generate_mass_status(None).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "unresolved Derive venue binding for COLD-BINDING"
    );

    if (7..=10).contains(&operation) {
        let cancel = CancelOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            Some(old_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        match operation {
            7 => tc.client.cancel_order(cancel).unwrap(),
            8 => tc
                .client
                .modify_order(ModifyOrder::new(
                    TraderId::from("TRADER-001"),
                    Some(ClientId::from("DERIVE")),
                    StrategyId::from("S-1"),
                    instrument_id,
                    cid,
                    Some(old_id),
                    Some(Quantity::from("2.000")),
                    Some(Price::from("3506.00")),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap(),
            9 => assert_eq!(
                tc.client
                    .cancel_all_orders(CancelAllOrders::new(
                        TraderId::from("TRADER-001"),
                        Some(ClientId::from("DERIVE")),
                        StrategyId::from("S-1"),
                        instrument_id,
                        Some(OrderSide::Buy),
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                    ))
                    .unwrap_err()
                    .to_string(),
                "unresolved Derive venue binding for COLD-BINDING"
            ),
            10 => assert_eq!(
                tc.client
                    .batch_cancel_orders(BatchCancelOrders::new(
                        TraderId::from("TRADER-001"),
                        Some(ClientId::from("DERIVE")),
                        StrategyId::from("S-1"),
                        instrument_id,
                        vec![
                            CancelOrder {
                                client_order_id: ClientOrderId::from("BATCH-KNOWN"),
                                venue_order_id: Some(VenueOrderId::from("batch-known")),
                                command_id: UUID4::new(),
                                ..cancel.clone()
                            },
                            cancel,
                        ],
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                    ))
                    .unwrap_err()
                    .to_string(),
                "unresolved Derive venue binding for COLD-BINDING"
            ),
            _ => unreachable!(),
        }

        if operation == 7 || operation == 8 {
            assert_unresolved_command_denial(&mut tc, operation, cid, old_id).await;
        }
    }

    let channel = format!("{TEST_SUBACCOUNT}.orders");
    ws_state.push_notification(make_subscription_frame(
        &channel,
        &json!([
            order_json_with(
                old_id.as_str(),
                cid.as_str(),
                "buy",
                "ETH-PERP",
                1_700_000_003_000,
                if operation == 12 {
                    "expired"
                } else {
                    "cancelled"
                }
            ),
            order_json_with(
                "external-barrier",
                "EXTERNAL-BARRIER",
                "buy",
                "ETH-PERP",
                1_700_000_004_000,
                "open"
            ),
        ]),
    ));

    let event = drain_until(
        &mut tc.rx,
        |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::Canceled(_) | OrderEventAny::Expired(_))
                    | ExecutionEvent::Report(ExecutionReport::Order(_))
            )
        },
        "deferred old cancellation or external barrier",
    )
    .await;

    let event = if operation == 12 {
        let ExecutionEvent::Order(OrderEventAny::Expired(expired)) = event else {
            panic!("definitive original expiry resolves restored pending request: {event:?}");
        };

        assert_eq!(expired.client_order_id, cid);
        assert_eq!(expired.venue_order_id, Some(old_id));
        assert_eq!(expired.instrument_id, instrument_id);
        assert_eq!(expired.strategy_id, StrategyId::from("S-1"));
        assert_eq!(expired.account_id, Some(AccountId::from("DERIVE-001")));
        assert_eq!(expired.ts_event, UnixNanos::from(1_700_000_003_000_000_000));
        tc.client.generate_mass_status(None).await.unwrap();
        drain_until(
            &mut tc.rx,
            |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_))),
            "external barrier after original expiry",
        )
        .await
    } else {
        event
    };

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        panic!("unresolved tracked binding must retain old lifecycle authority: {event:?}");
    };

    assert_eq!(
        report.venue_order_id,
        VenueOrderId::from("external-barrier")
    );
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("EXTERNAL-BARRIER"))
    );
    tc.client.disconnect().await.unwrap();
    assert!(ws_state.cancelled_orders.lock().await.is_empty());
    assert!(ws_state.cancelled_labels.lock().await.is_empty());
    assert!(ws_state.replace_orders.lock().await.is_empty());
}

async fn assert_unresolved_command_denial(
    tc: &mut TestClient,
    operation: u8,
    cid: ClientOrderId,
    old_id: VenueOrderId,
) {
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Order(_)),
        "unresolved command rejection",
    )
    .await;

    match event {
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) if operation == 7 => {
            assert_eq!(event.client_order_id, cid);
            assert_eq!(event.venue_order_id, Some(old_id));
            assert_eq!(
                event.reason,
                "unresolved Derive venue binding for COLD-BINDING"
            );
        }
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) if operation == 8 => {
            assert_eq!(event.client_order_id, cid);
            assert_eq!(event.venue_order_id, Some(old_id));
            assert_eq!(
                event.reason,
                "unresolved Derive venue binding for COLD-BINDING"
            );
        }
        other => panic!("expected matching local command denial, received {other:?}"),
    }
}

#[rstest]
#[case::orders(false)]
#[case::fills(true)]
#[tokio::test]
async fn test_targeted_report_collection_rejects_incomplete_coverage(#[case] fills: bool) {
    let state = RestState::default();
    let mut bad_trade = sample_trade_json("bad-coverage-trade", "coverage-order", "ETH-PERP");
    bad_trade["direction"] = json!("unsupported-side");
    *state.trade_history_response.lock().await = json!({
        "trades": [sample_trade_json("good-coverage-trade", "coverage-order", "ETH-PERP"), bad_trade],
        "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": [order_json_with("coverage-order", "COVERAGE", "buy", "ETH-PERP", 1_700_000_001_000, "filled"),
            order_json_with(" ", "INVALID", "buy", "ETH-PERP", 1_700_000_002_000, "filled")],
        "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();
    let error = if fills {
        tc.client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap_err()
    } else {
        tc.client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                false,
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap_err()
    };

    assert_eq!(
        error.to_string(),
        if fills {
            "incomplete Derive fill report coverage"
        } else {
            "incomplete Derive order report coverage"
        }
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::expired_instrument("expired-unrelated", "EXPIRED-PERP", "filled")]
#[case::malformed_active_row(" ", "ETH-PERP", "open")]
#[tokio::test]
async fn test_startup_owned_order_ignores_unrelated_historical_metadata(
    #[case] order_id: &str,
    #[case] instrument_name: &str,
    #[case] status: &str,
    #[values(None, Some(vec![InstrumentId::from("BTC-PERP.DERIVE")]))] load_ids: Option<
        Vec<InstrumentId>,
    >,
) {
    let state = RestState::default();
    let cid = ClientOrderId::from("RESTORE-SCOPED");
    let native_id = VenueOrderId::from("restore-scoped-native");
    *state.order_history_response.lock().await = json!({
        "orders": [order_json_with(order_id, "UNRELATED", "buy", instrument_name, 1_700_000_002_000, status)],
        "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let ws = WsState::default();

    let mut tc = build_report_client_with_config(state.clone(), ws.clone(), None, |mut config| {
        config.load_ids = load_ids;
        config
    })
    .await;

    let order = accepted_order(
        build_limit_order(
            InstrumentId::from("ETH-PERP.DERIVE"),
            cid,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        native_id,
        AccountId::from("DERIVE-001"),
    );
    add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));

    tc.client.connect().await.unwrap();
    let connected = tc.client.is_connected();
    let connections = ws.connection_count.load(Ordering::SeqCst);
    let calls = state.order_history_calls.lock().await.clone();
    tc.client.disconnect().await.unwrap();

    assert!(connected);
    assert_eq!(connections, 1);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["instrument_name"], json!("ETH-PERP"));
    assert_eq!(calls[0]["subaccount_id"], json!(TEST_SUBACCOUNT));
}

#[rstest]
#[case::history_failure(0)]
#[case::fill_failure(1)]
#[case::position_failure(2)]
#[case::salvaged_trade(3)]
#[case::history_failure_with_fill(4)]
#[case::history_undecodable(5)]
#[case::history_pagination_changes(6)]
#[tokio::test]
async fn test_mass_status_partial_sources_obey_report_window(
    #[case] source: u8,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await = json!({"orders": [order_json_with("partial-source-order", "PARTIAL-SOURCE", "buy", "ETH-PERP", 1_700_000_001_000, "open")], "subaccount_id": TEST_SUBACCOUNT});
    *state.trigger_orders_response.lock().await = json!({"orders": [trigger_order_json_with("partial-source-trigger", "PARTIAL-TRIGGER", "sell", "ETH-PERP", 1_700_000_001_500, "market", "untriggered", "3582", "3600", "mark", "stoploss")], "subaccount_id": TEST_SUBACCOUNT});
    let error = json!({"id": 1, "error": {"code": -32602, "message": "source unavailable"}});
    match source {
        0 => *state.order_history_response.lock().await = error,
        1 => *state.trade_history_response.lock().await = error,
        2 => *state.positions_response.lock().await = error,
        3 => {
            let mut trade =
                sample_trade_json("partial-source-trade", "partial-source-order", "ETH-PERP");
            trade["direction"] = json!("future-direction");
            *state.trade_history_response.lock().await = json!({"trades": [sample_trade_json("valid-source-trade", "partial-source-order", "ETH-PERP"), trade], "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
        }
        4 => {
            *state.order_history_response.lock().await = error;
            *state.trade_history_response.lock().await = json!({
                "trades": [sample_trade_json("orphan-source-trade", "closed-source-order", "ETH-PERP")],
                "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
            });
            *state.get_order_response.lock().await = json!({
                "id": 1, "error": {"code": 11006, "message": "Does not exist", "data": null},
            });
        }
        5 => {
            let mut order = order_json_with(
                "undecodable",
                "UNDECODABLE",
                "buy",
                "ETH-PERP",
                1_700_000_001_000,
                "open",
            );
            order["amount"] = json!("invalid");
            *state.order_history_response.lock().await = json!({
                "orders": [order], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
            });
        }
        6 => {
            *state.order_history_pages.lock().await = [(2, 1), (3, 2), (4, 1), (5, 2), (6, 1), (7, 2)]
                .map(|(count, page)| json!({
                    "orders": [pagination_record(false, page)],
                    "pagination": {"count": count, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT,
                }))
                .to_vec();
        }
        _ => unreachable!(),
    }

    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();

    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();

    if let Some(minutes) = lookback {
        let mass = result.unwrap().unwrap();
        assert!(!mass.reports_complete());
        assert_eq!(
            mass.lookback_start(),
            Some(
                mass.ts_init
                    .saturating_sub(DurationNanos::try_from_mins(minutes).unwrap())
            )
        );
        let orders = mass.order_reports();
        assert_eq!(orders.len(), 2);
        let resting = &orders[&VenueOrderId::from("partial-source-order")];
        assert_eq!(
            resting.client_order_id,
            Some(ClientOrderId::from("PARTIAL-SOURCE"))
        );
        assert_eq!(resting.order_type, OrderType::Limit);
        assert_eq!(resting.order_side, Some(OrderSide::Buy));
        assert_eq!(resting.order_status, OrderStatus::Accepted);
        let trigger = &orders[&VenueOrderId::from("partial-source-trigger")];
        assert_eq!(
            trigger.client_order_id,
            Some(ClientOrderId::from("PARTIAL-TRIGGER"))
        );
        assert_eq!(trigger.order_type, OrderType::StopMarket);
        assert_eq!(trigger.order_side, Some(OrderSide::Sell));
        assert_eq!(trigger.order_status, OrderStatus::Accepted);
        assert_eq!(trigger.trigger_price, Some(Price::from("3600.00")));
        assert_eq!(
            mass.fill_reports().len(),
            usize::from(source == 3 || source == 4)
        );
        assert_eq!(mass.position_reports().len(), usize::from(source != 2));

        if source == 4 {
            let fills = &mass.fill_reports()[&VenueOrderId::from("closed-source-order")];
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].account_id, AccountId::from("DERIVE-001"));
            assert_eq!(fills[0].trade_id, TradeId::from("orphan-source-trade"));
            assert_eq!(
                fills[0].instrument_id,
                InstrumentId::from("ETH-PERP.DERIVE")
            );
            assert_eq!(
                fills[0].venue_order_id,
                VenueOrderId::from("closed-source-order")
            );
            assert_eq!(
                fills[0].client_order_id,
                Some(ClientOrderId::from("STRAT-O-1"))
            );
            assert_eq!(fills[0].order_side, OrderSide::Buy);
            assert_eq!(fills[0].last_qty.as_decimal(), dec!(1));
            assert_eq!(fills[0].last_px.as_decimal(), dec!(3505));
            assert_eq!(
                fills[0].commission,
                Money::from_decimal(dec!(0.5), Currency::USDC()).unwrap()
            );
            assert_eq!(fills[0].liquidity_side, LiquiditySide::Taker);
            assert_eq!(fills[0].avg_px, None);
            assert_eq!(fills[0].venue_position_id, None);
            assert_eq!(
                fills[0].ts_event,
                UnixNanos::from(1_700_000_002_000_000_000_u64)
            );
            assert_eq!(state.get_order_calls.lock().await.len(), 0);
            assert_eq!(state.order_history_calls.lock().await.len(), 1);
        }

        return;
    }

    let error = result.unwrap_err();

    if source == 3 {
        assert_eq!(error.to_string(), "incomplete Derive report coverage");
    } else if source >= 5 {
        assert_eq!(error.to_string(), "failed to fetch Derive order history");
        assert!(matches!(
            error.downcast_ref::<DeriveHttpError>(),
            Some(DeriveHttpError::Decode(_) | DeriveHttpError::Serde(_))
        ));
    } else {
        assert!(
            matches!(error.downcast_ref::<DeriveHttpError>(), Some(DeriveHttpError::JsonRpc {code: -32602, message, ..}) if message == "source unavailable")
        );
    }
}

#[rstest]
#[case::open_orders("open_orders")]
#[case::trigger_orders("trigger_orders")]
#[tokio::test]
async fn test_mass_status_fails_without_active_order_source(
    #[case] source: &str,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let error = json!({"id": 1, "error": {"code": -32602, "message": "source unavailable"}});
    match source {
        "open_orders" => *state.open_orders_response.lock().await = error,
        "trigger_orders" => *state.trigger_orders_response.lock().await = error,
        _ => unreachable!(),
    }

    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();

    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "failed to fetch Derive active orders");
    assert!(
        matches!(error.downcast_ref::<DeriveHttpError>(), Some(DeriveHttpError::JsonRpc {code: -32602, message, ..}) if message == "source unavailable")
    );
}

#[rstest]
#[case::open_orders("open_orders", "open")]
#[case::trigger_orders("trigger_orders", "untriggered")]
#[case::order_history("order_history", "open")]
#[tokio::test]
async fn test_mass_status_active_row_obeys_instrument_scope(
    #[case] source: &str,
    #[case] status: &str,
    #[values("malformed", "unmapped")] defect: &str,
    #[values(false, true)] in_scope: bool,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    let closed = order_json_with(
        "valid-closed",
        "VALID-CLOSED",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "filled",
    );
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.trade_history_response.lock().await = json!({
        "trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": [closed.clone()], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut load_ids = vec![InstrumentId::from("ETH-PERP.DERIVE")];
    if in_scope {
        load_ids.push(InstrumentId::from("UNLOADED-PERP.DERIVE"));
    }

    let mut tc = build_client_with_config(state.clone(), WsState::default(), None, |mut config| {
        config.load_ids = Some(load_ids);
        config
    })
    .await;

    tc.client
        .cache_instrument(serde_json::from_value(sample_instrument_json()).unwrap())
        .unwrap();
    tc.client.connect().await.unwrap();

    let mut row = trigger_order_json_with(
        "active-row",
        "ACTIVE-ROW",
        "sell",
        if defect == "malformed" && in_scope {
            "ETH-PERP"
        } else {
            "UNLOADED-PERP"
        },
        1_700_000_002_000,
        "market",
        status,
        "3582",
        "3600",
        "mark",
        "stoploss",
    );

    if defect == "malformed" {
        row["order_id"] = json!(" ");
    }

    let active = json!({"orders": [row.clone()], "subaccount_id": TEST_SUBACCOUNT});
    match source {
        "open_orders" => *state.open_orders_response.lock().await = active,
        "trigger_orders" => *state.trigger_orders_response.lock().await = active,
        "order_history" => {
            *state.order_history_response.lock().await = json!({
                "orders": [closed, row], "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
            });
        }
        _ => unreachable!(),
    }

    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();

    if in_scope {
        let expected = if defect == "malformed" {
            "failed to parse active Derive order \" \" on ETH-PERP"
        } else {
            "missing Derive instrument metadata for UNLOADED-PERP.DERIVE"
        };

        assert_eq!(result.unwrap_err().to_string(), expected);
    } else {
        let mass = result.unwrap().unwrap();
        assert!(mass.reports_complete());
        assert_eq!(
            mass.order_reports().into_keys().collect::<Vec<_>>(),
            [VenueOrderId::from("valid-closed")]
        );
    }
}

#[rstest]
#[case::malformed_closed_row(
    vec![order_json_with(" ", "BAD-HISTORY", "buy", "ETH-PERP", 1_700_000_002_000, "filled")],
    false,
    1,
    Some("ACTIVE-HISTORY"),
)]
#[case::reused_label(
    vec![order_json_with("closed", "ACTIVE-HISTORY", "buy", "ETH-PERP", 1_700_000_002_000, "filled")],
    true,
    2,
    None,
)]
#[tokio::test]
async fn test_mass_status_retains_active_history_row_missing_from_open_orders(
    #[case] closed: Vec<Value>,
    #[case] complete: bool,
    #[case] order_count: usize,
    #[case] client_order_id: Option<&str>,
) {
    let state = RestState::default();
    let mut history = vec![order_json_with(
        "active-history",
        "ACTIVE-HISTORY",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    )];
    history.extend(closed);
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.trade_history_response.lock().await = json!({
        "trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "pagination": {"count": 2, "num_pages": 1},
        "orders": history, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();

    let mass = tc
        .client
        .generate_mass_status(Some(10_000_000))
        .await
        .unwrap()
        .unwrap();
    tc.client.disconnect().await.unwrap();

    assert_eq!(mass.reports_complete(), complete);
    let orders = mass.order_reports();
    assert_eq!(orders.len(), order_count);
    let report = &orders[&VenueOrderId::from("active-history")];
    assert_eq!(
        report.client_order_id,
        client_order_id.map(ClientOrderId::from)
    );
    assert_eq!(report.order_status, OrderStatus::Accepted);
}

#[rstest]
#[tokio::test]
async fn test_mass_status_closed_history_row_supersedes_active_row(
    #[values(false, true)] reverse_history: bool,
) {
    let state = RestState::default();

    let row = |ts, status| {
        order_json_with(
            "closed-later",
            "CLOSED-LATER",
            "buy",
            "ETH-PERP",
            ts,
            status,
        )
    };

    let mut history = vec![
        row(1_700_000_001_000, "open"),
        row(1_700_000_002_000, "cancelled"),
    ];

    if reverse_history {
        history.reverse();
    }

    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.trade_history_response.lock().await = json!({
        "trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": history, "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();

    let mass = tc
        .client
        .generate_mass_status(Some(1))
        .await
        .unwrap()
        .unwrap();
    tc.client.disconnect().await.unwrap();

    assert!(mass.reports_complete());
    assert_eq!(mass.order_reports().len(), 0);
}

#[rstest]
#[tokio::test]
async fn test_bounded_mass_status_rejects_malformed_active_row_beside_valid_snapshot() {
    let state = RestState::default();
    let valid = order_json_with(
        "active",
        "ACTIVE",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    let mut malformed = valid.clone();
    malformed["last_update_timestamp"] = json!(1_700_000_002_000_i64);
    malformed["limit_price"] = json!("0");
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({
        "orders": [valid, malformed], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();

    let result = tc.client.generate_mass_status(Some(10_000_000)).await;
    tc.client.disconnect().await.unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        "failed to parse active Derive order \"active\" on ETH-PERP"
    );
}

#[rstest]
#[case::closed_only(&[("conflict", 1, "filled", "buy"), ("conflict", 1, "filled", "sell")], None)]
#[case::with_active(
    &[
        ("active", 1, "open", "buy"),
        ("active", 2, "cancelled", "buy"),
        ("conflict", 1, "filled", "buy"),
        ("conflict", 1, "filled", "sell"),
    ],
    Some("Conflicting Derive order identity for conflict"),
)]
#[case::reopened(
    &[("reopened", 1, "cancelled", "buy"), ("reopened", 2, "open", "buy"), ("reopened", 3, "cancelled", "buy")],
    Some("Conflicting Derive order status for reopened"),
)]
#[tokio::test]
async fn test_bounded_mass_status_conflicting_history_rows(
    #[case] rows: &[(&str, i64, &str, &str)],
    #[case] expected_error: Option<&str>,
) {
    let state = RestState::default();

    let history: Vec<_> = rows
        .iter()
        .map(|&(id, secs, status, side)| {
            order_json_with(
                id,
                id,
                side,
                "ETH-PERP",
                1_700_000_000_000 + secs * 1_000,
                status,
            )
        })
        .collect();

    let count = rows.chunk_by(|a, b| a.0 == b.0).count();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});
    *state.trade_history_response.lock().await = json!({
        "trades": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT,
    });
    *state.order_history_response.lock().await = json!({
        "orders": history, "pagination": {"count": count, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT,
    });
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();

    let result = tc.client.generate_mass_status(Some(10_000_000)).await;
    tc.client.disconnect().await.unwrap();

    if let Some(expected) = expected_error {
        assert_eq!(result.unwrap_err().to_string(), expected);
    } else {
        let mass = result.unwrap().unwrap();
        assert!(!mass.reports_complete());
        assert_eq!(mass.order_reports().len(), 0);
    }
}

#[rstest]
#[case::matching("matching")]
#[case::nonce("nonce")]
#[case::parent("parent")]
#[case::side("side")]
#[tokio::test]
async fn test_rest_recovers_only_correlated_pending_replace(
    #[case] proof: &str,
    #[values(false, true)] historical: bool,
    #[values(0, 1, 2, 3)] request: u8,
) {
    let state = RestState::default();
    let ws = WsState::default();
    let cid = ClientOrderId::from("REST-REPLACE");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let old_id = VenueOrderId::from("rest-parent");
    let new_id = VenueOrderId::from("rest-child");
    let mut parent = order_json_with(
        old_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "open",
    );
    *ws.order_reply.lock().await = Some(json!({"result": {"order": parent.clone(), "trades": []}}));
    *ws.replace_reply.lock().await =
        Some(json!({"error": {"code": 9000, "message": "confirmation timeout"}}));
    let mut tc = build_report_client(state.clone(), ws.clone()).await;
    tc.client.connect().await.unwrap();
    wait_for_private_subscription(&ws).await;
    drain_initial_account_state(&mut tc).await;
    let order = build_limit_order(
        instrument_id,
        cid,
        OrderSide::Buy,
        Price::from("3500.00"),
        Quantity::from("1.000"),
    );
    submit_cached_order(&tc, &order);
    let _accepted = drain_until(
        &mut tc.rx,
        |e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))),
        "accepted parent",
    )
    .await;
    tc.client
        .modify_order(ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("DERIVE")),
            StrategyId::from("S-1"),
            instrument_id,
            cid,
            Some(old_id),
            Some(Quantity::from("2.000")),
            Some(Price::from("3505.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until(
        || {
            let ws = ws.clone();
            async move { !ws.replace_orders.lock().await.is_empty() }
        },
        "replace transmitted",
    )
    .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(150), tc.rx.recv())
            .await
            .is_err()
    );
    parent["order_status"] = json!("cancelled");
    let mut child = order_json_with(
        new_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    child["amount"] = json!("2.000");
    child["limit_price"] = json!("3505.00");
    child["replaced_order_id"] = json!(old_id.as_str());
    child["nonce"] = ws.replace_orders.lock().await[0]["nonce"].clone();
    let nonce = child["nonce"].as_str().unwrap().parse::<u64>().unwrap();
    let created_ms = nonce.saturating_sub(3_600_000_000_000) / 1_000_000;
    child["creation_timestamp"] = json!(created_ms);
    child["last_update_timestamp"] = json!(created_ms + 1);

    match proof {
        "nonce" => {
            child["nonce"] =
                json!((child["nonce"].as_str().unwrap().parse::<u64>().unwrap() + 1).to_string());
        }
        "parent" => child["replaced_order_id"] = json!("other-parent"),
        "side" => child["direction"] = json!("sell"),
        "matching" => (),
        _ => unreachable!(),
    }

    *state.open_orders_response.lock().await = json!({"orders": if historical {vec![]} else {vec![child.clone()]}, "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({"orders": if historical {vec![parent.clone(), child.clone()]} else {vec![parent.clone()]}, "pagination": {"count": if historical {2} else {1}, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    state
        .get_order_responses
        .lock()
        .await
        .insert(old_id.to_string(), parent);
    state
        .get_order_responses
        .lock()
        .await
        .insert(new_id.to_string(), child);

    let result = match request {
        0 => {
            tc.client
                .generate_order_status_report(&GenerateOrderStatusReport::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    Some(instrument_id),
                    Some(cid),
                    None,
                    None,
                    None,
                    None,
                ))
                .await
        }
        1 => tc
            .client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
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
            .map(|reports| reports.into_iter().find(|r| r.venue_order_id == new_id)),
        2 => tc
            .client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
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
            .map(|reports| {
                assert!(reports.is_empty());
                None
            }),
        3 => tc.client.generate_mass_status(None).await.map(|mass| {
            let mass = mass.unwrap();
            assert!(mass.reports_complete());
            mass.order_reports().get(&new_id).cloned()
        }),
        _ => unreachable!(),
    };

    if proof == "matching" {
        let report = result.unwrap();
        let event = drain_until(
            &mut tc.rx,
            |e| matches!(e, ExecutionEvent::Order(_)),
            "REST replacement update",
        )
        .await;

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = event else {
            panic!("expected update, received {event:?}")
        };

        assert_eq!(update.client_order_id, cid);
        assert_eq!(update.venue_order_id, Some(new_id));
        assert_eq!(update.quantity, Quantity::from("2.000"));
        assert_eq!(update.price, Some(Price::from("3505.00")));

        if let Some(report) = report {
            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.venue_order_id, new_id);
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert_eq!(report.quantity, Quantity::from("2.000"));
            assert_eq!(report.filled_qty, Quantity::from("0.000"));
            assert_eq!(report.price, Some(Price::from("3505.00")));
        } else {
            assert_eq!(request, 2);
        }

        assert!(tc.rx.try_recv().is_err());
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            if proof == "side" {
                "Native replacement order side does not match"
            } else {
                "unresolved Derive venue binding for REST-REPLACE"
            }
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), tc.rx.recv())
                .await
                .is_err()
        );
    }

    let history_calls = state.order_history_calls.lock().await;

    if historical || matches!(proof, "nonce" | "parent") {
        assert_eq!(history_calls[0]["from_timestamp"], json!(created_ms));
        assert!(history_calls[0].get("to_timestamp").is_none());
    } else if proof == "side" {
        assert_eq!(history_calls.len(), 0);
    }

    drop(history_calls);
    assert_eq!(ws.replace_orders.lock().await.len(), 1);
    assert!(ws.cancelled_orders.lock().await.is_empty());
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[case::settles(false)]
#[case::exhausts(true)]
#[tokio::test]
async fn test_private_pagination_restarts_complete_scan(
    #[case] exhausts: bool,
    #[values(false, true)] fills: bool,
) {
    let state = RestState::default();
    *state.open_orders_response.lock().await =
        json!({"orders": [], "subaccount_id": TEST_SUBACCOUNT});

    let field = if fills { "trades" } else { "orders" };
    let mut responses = Vec::new();

    for (count, records) in if exhausts {
        vec![
            (2, vec![1]),
            (3, vec![2]),
            (4, vec![1]),
            (5, vec![2]),
            (6, vec![1]),
            (7, vec![2]),
        ]
    } else {
        vec![(2, vec![9]), (3, vec![2]), (3, vec![1, 2]), (3, vec![3])]
    } {
        let mut response = json!({"pagination": {"count": count, "num_pages": 2}, "subaccount_id": TEST_SUBACCOUNT});
        response[field] = json!(
            records
                .into_iter()
                .map(|page| pagination_record(fills, page))
                .collect::<Vec<_>>()
        );
        responses.push(response);
    }

    if fills {
        *state.trade_history_pages.lock().await = responses;
    } else {
        *state.order_history_pages.lock().await = responses;
    }

    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = if fills {
        tc.client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(InstrumentId::from("ETH-PERP.DERIVE")),
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .map(|reports| {
                reports
                    .into_iter()
                    .map(|r| r.venue_order_id)
                    .collect::<Vec<_>>()
            })
    } else {
        tc.client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                false,
                Some(InstrumentId::from("ETH-PERP.DERIVE")),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .map(|reports| {
                reports
                    .into_iter()
                    .map(|r| r.venue_order_id)
                    .collect::<Vec<_>>()
            })
    };

    if exhausts {
        assert_eq!(
            result.unwrap_err().to_string(),
            "decode error: Derive page count changed during collection"
        );
    } else {
        assert_eq!(
            result.unwrap(),
            vec![
                VenueOrderId::from("page-order-1"),
                VenueOrderId::from("page-order-2"),
                VenueOrderId::from("page-order-3")
            ]
        );
    }

    let calls = if fills {
        state.trade_history_calls.lock().await.clone()
    } else {
        state.order_history_calls.lock().await.clone()
    };

    assert_eq!(
        calls
            .iter()
            .map(|r| r["page"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        if exhausts {
            vec![1, 2, 1, 2, 1, 2]
        } else {
            vec![1, 2, 1, 2]
        }
    );
    tc.client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reports_leave_uncached_replacement_unprojected(#[values(0, 1, 2, 3, 4)] request: u8) {
    let state = RestState::default();
    let mut current = order_json_with(
        "foreign-current",
        "FOREIGN-REPLACEMENT",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    current["amount"] = json!("0.7");
    current["filled_amount"] = json!("0.2");
    current["average_price"] = json!("3505");
    current["replaced_order_id"] = json!("unavailable-parent");
    *state.open_orders_response.lock().await =
        json!({"orders": [current.clone()], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({
        "orders": [current.clone()], "pagination": {"count": 1, "num_pages": 1},
        "subaccount_id": TEST_SUBACCOUNT,
    });
    state
        .get_order_responses
        .lock()
        .await
        .insert("foreign-current".to_string(), current);
    let registry = SocketReconnectRegistry::default();
    let mut tc = build_report_client_with_config(
        state.clone(),
        WsState::default(),
        (request == 4).then_some(&registry),
        |config| config,
    )
    .await;
    tc.client.connect().await.unwrap();

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        request == 0,
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
    );

    let result = if request == 4 {
        request_execution_reconnect(&registry);

        let event = drain_until(
            &mut tc.rx,
            |event| {
                matches!(
                    event,
                    ExecutionEvent::Report(ExecutionReport::MassStatus(_))
                )
            },
            "Uncached replacement reconnect report",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::MassStatus(status)) = event else {
            unreachable!();
        };

        Ok(status.order_reports().values().cloned().collect::<Vec<_>>())
    } else if request == 3 {
        tc.client
            .query_order(QueryOrder::new(
                TraderId::from("TRADER-001"),
                None,
                StrategyId::from("EXTERNAL"),
                InstrumentId::from("ETH-PERP.DERIVE"),
                ClientOrderId::from("FOREIGN-REPLACEMENT"),
                Some(VenueOrderId::from("foreign-current")),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        let event = drain_until(
            &mut tc.rx,
            |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_))),
            "Uncached replacement query report",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            unreachable!();
        };

        Ok(vec![*report])
    } else if request == 2 {
        tc.client
            .generate_order_status_report(&GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(InstrumentId::from("ETH-PERP.DERIVE")),
                Some(ClientOrderId::from("FOREIGN-REPLACEMENT")),
                Some(VenueOrderId::from("foreign-current")),
                None,
                None,
                None,
            ))
            .await
            .map(|report| report.into_iter().collect::<Vec<_>>())
    } else {
        tc.client.generate_order_status_reports(&cmd).await
    };

    tc.client.disconnect().await.unwrap();
    let reports = result.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].client_order_id,
        Some(ClientOrderId::from("FOREIGN-REPLACEMENT"))
    );
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from("foreign-current")
    );
    assert_eq!(reports[0].quantity, Quantity::from("0.700"));
    assert_eq!(reports[0].filled_qty, Quantity::from("0.200"));
    assert_eq!(reports[0].avg_px, Some(dec!(3505)));
    assert_eq!(
        *state.get_order_calls.lock().await,
        if matches!(request, 2 | 3) {
            vec![json!({"subaccount_id": TEST_SUBACCOUNT, "order_id": "foreign-current"})]
        } else {
            Vec::<Value>::new()
        },
    );
}

#[rstest]
#[case::history_fetch_failure(0, Some(1))]
#[case::history_conversion_failure(1, Some(1))]
#[case::fill_failure(2, Some(1))]
#[case::position_failure(3, Some(1))]
#[case::open_failure(4, Some(1))]
#[case::missing_parent_trade_bounded(5, Some(1))]
#[case::missing_parent_trade_unbounded(5, None)]
#[case::wrong_leg_totals_bounded(6, Some(1))]
#[case::wrong_leg_totals_unbounded(6, None)]
#[case::missing_current_trade_bounded(7, Some(1))]
#[case::missing_current_trade_unbounded(7, None)]
#[tokio::test]
async fn test_fresh_cache_replacement_requires_complete_reports(
    #[case] source: u8,
    #[case] lookback: Option<u64>,
) {
    let state = RestState::default();
    let cid = ClientOrderId::from("INCOMPLETE-CHAIN");
    let parent_id = VenueOrderId::from("incomplete-parent");
    let current_id = VenueOrderId::from("incomplete-current");
    let now_ms = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000;
    let mut parent = order_json_with(
        parent_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        i64::try_from(now_ms - 2_000).unwrap(),
        "cancelled",
    );
    parent["creation_timestamp"] = json!(now_ms - 3_000);
    parent["amount"] = json!("1.0");
    parent["filled_amount"] = json!("0.3");
    parent["average_price"] = json!("3500");
    let mut current = order_json_with(
        current_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        i64::try_from(now_ms - 1_000).unwrap(),
        "open",
    );
    current["creation_timestamp"] = json!(now_ms - 1_000);
    current["amount"] = json!("0.7");
    current["filled_amount"] = json!(if source >= 5 { "0.2" } else { "0" });
    current["average_price"] = json!(if source >= 5 { "3505" } else { "0" });
    current["replaced_order_id"] = json!(parent_id.as_str());
    *state.open_orders_response.lock().await =
        json!({"orders": [current.clone()], "subaccount_id": TEST_SUBACCOUNT});
    let source_error = json!({"id": 1, "error": {"code": -32602, "message": "source unavailable"}});

    let history = if source == 1 {
        vec![
            parent.clone(),
            order_json_with(
                " ",
                "MALFORMED-HISTORY",
                "buy",
                "ETH-PERP",
                i64::try_from(now_ms - 1_000).unwrap(),
                "filled",
            ),
        ]
    } else {
        vec![parent.clone(), current]
    };

    *state.order_history_response.lock().await = if source == 0 {
        source_error.clone()
    } else {
        json!({"orders": history, "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT})
    };

    let mut fill = trade_json_with_label(
        "incomplete-parent-fill",
        parent_id.as_str(),
        "ETH-PERP",
        cid.as_str(),
    );
    fill["timestamp"] = json!(now_ms - 2_000);
    fill["trade_amount"] = json!("0.3");
    fill["trade_price"] = json!("3500");
    fill["trade_fee"] = json!("0.03");
    let mut trades = vec![fill];

    if source >= 5 {
        let mut child = trade_json_with_label(
            "incomplete-current-fill",
            current_id.as_str(),
            "ETH-PERP",
            cid.as_str(),
        );
        child["timestamp"] = json!(now_ms - 1_000);
        child["trade_amount"] = json!("0.2");
        child["trade_price"] = json!("3505");
        child["trade_fee"] = json!("0.05");
        trades.push(child);

        match source {
            5 => {
                trades.remove(0);
            }
            6 => {
                trades[0]["trade_amount"] = json!("0.2");
                trades[1]["trade_amount"] = json!("0.3");
            }
            7 => {
                trades.pop();
            }
            _ => unreachable!(),
        }
    }

    *state.trade_history_response.lock().await = json!({"trades": trades, "pagination": {"count": trades.len(), "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await = json!({"positions": [sample_position_json("ETH-PERP", if source >= 5 { "0.5" } else { "0.3" })], "subaccount_id": TEST_SUBACCOUNT});
    match source {
        2 => *state.trade_history_response.lock().await = source_error,
        3 => *state.positions_response.lock().await = source_error,
        4 => *state.open_orders_response.lock().await = source_error,
        _ => {}
    }

    state
        .get_order_responses
        .lock()
        .await
        .insert(parent_id.to_string(), parent);
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();
    let error = result.unwrap_err();

    let expected = match source {
        0..=3 => "Incomplete reports for uncached replacement",
        4 => "failed to fetch Derive active orders",
        _ => "Incomplete native fills for uncached replacement",
    };

    assert!(error.to_string().contains(expected), "{error:#}");
    assert_eq!(
        tc.cache.borrow().orders(None, None, None, None, None).len(),
        0
    );
}

#[rstest]
#[case::empty_cache(false, 0, false)]
#[case::cached_control(true, 0, false)]
#[case::ancestor_before_window(false, 120_000, false)]
#[case::streamed_parent_fill(false, 0, true)]
#[tokio::test]
async fn test_fresh_cache_replacement_successor(
    #[case] cached: bool,
    #[case] ancestor_age_ms: u64,
    #[case] streamed_parent_fill: bool,
    #[values(false, true)] child_fill: bool,
    #[values(false, true)] bounded: bool,
    #[values(false, true)] stale_parent: bool,
    #[values(false, true)] reverse_history: bool,
) {
    let epoch_ms = if bounded {
        get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000 - 4_000
    } else {
        1_700_000_002_000
    };

    let parent_ms = epoch_ms - ancestor_age_ms;
    let state = RestState::default();
    let cid = ClientOrderId::from("FRESH-REPLACEMENT");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let parent_id = VenueOrderId::from("fresh-parent");
    let current_id = VenueOrderId::from("fresh-current");
    let mut parent = order_json_with(
        parent_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        i64::try_from(parent_ms).unwrap(),
        "cancelled",
    );
    parent["creation_timestamp"] = json!(parent_ms - 1_000);
    parent["amount"] = json!("1.0");
    parent["filled_amount"] = json!("0.3");
    parent["average_price"] = json!("3500");
    let mut current = order_json_with(
        current_id.as_str(),
        cid.as_str(),
        "buy",
        "ETH-PERP",
        i64::try_from(epoch_ms + 1_000).unwrap(),
        "open",
    );
    current["amount"] = json!("0.7");
    current["filled_amount"] = json!(if child_fill { "0.2" } else { "0" });
    current["average_price"] = json!(if child_fill { "3505" } else { "0" });
    current["limit_price"] = json!("3505");
    current["creation_timestamp"] = json!(epoch_ms + 500);
    current["replaced_order_id"] = json!(parent_id.as_str());
    *state.open_orders_response.lock().await =
        json!({"orders":[current.clone()],"subaccount_id":TEST_SUBACCOUNT});
    let mut history = Vec::new();

    if stale_parent {
        let mut stale = parent.clone();
        stale["filled_amount"] = json!("0.2");
        stale["last_update_timestamp"] = json!(parent_ms - 200);
        history.push(stale);
    }

    history.push(parent.clone());
    if reverse_history {
        history.reverse();
    }

    *state.order_history_response.lock().await = json!({"orders":history,"pagination":{"count":1,"num_pages":1},"subaccount_id":TEST_SUBACCOUNT});
    let mut fill = trade_json_with_label(
        "fresh-parent-fill",
        parent_id.as_str(),
        "ETH-PERP",
        cid.as_str(),
    );
    fill["timestamp"] = json!(parent_ms);
    fill["trade_amount"] = json!("0.3");
    fill["trade_price"] = json!("3500");
    fill["trade_fee"] = json!("0.03");
    let mut trades = vec![fill];

    if child_fill {
        let mut child = trade_json_with_label(
            "fresh-current-fill",
            current_id.as_str(),
            "ETH-PERP",
            cid.as_str(),
        );
        child["timestamp"] = json!(epoch_ms + 1_000);
        child["trade_amount"] = json!("0.2");
        child["trade_price"] = json!("3505");
        child["trade_fee"] = json!("0.05");
        trades.push(child);
    }

    *state.trade_history_response.lock().await = json!({"trades":trades.clone(),"pagination":{"count":trades.len(),"num_pages":1},"subaccount_id":TEST_SUBACCOUNT});
    let mut position = sample_position_json("ETH-PERP", if child_fill { "0.5" } else { "0.3" });
    position["average_price"] = json!(if child_fill { "3502.16" } else { "3500.1" });
    *state.positions_response.lock().await =
        json!({"positions":[position],"subaccount_id":TEST_SUBACCOUNT});
    state
        .get_order_responses
        .lock()
        .await
        .insert(parent_id.as_str().to_string(), parent);
    state
        .get_order_responses
        .lock()
        .await
        .insert(current_id.as_str().to_string(), current);

    if bounded && ancestor_age_ms > 0 {
        state.order_history_pages.lock().await.push(json!({"orders": [], "pagination": {"count": 0, "num_pages": 0}, "subaccount_id": TEST_SUBACCOUNT}));
        state.trade_history_pages.lock().await.push(json!({"trades": trades.iter().skip(1).cloned().collect::<Vec<_>>(), "pagination": {"count": usize::from(child_fill), "num_pages": usize::from(child_fill)}, "subaccount_id": TEST_SUBACCOUNT}));
    }

    let ws_state = WsState::default();
    let mut tc = build_report_client(state.clone(), ws_state.clone()).await;
    assert_eq!(
        tc.cache.borrow().orders(None, None, None, None, None).len(),
        0
    );

    if cached {
        let mut order = accepted_order(
            build_limit_order(
                instrument_id,
                cid,
                OrderSide::Buy,
                Price::from("3500.00"),
                Quantity::from("1.000"),
            ),
            parent_id,
            AccountId::from("DERIVE-001"),
        );
        order
            .apply(OrderEventAny::Updated(OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                cid,
                Quantity::from("1.000"),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                Some(current_id),
                order.account_id(),
                Some(Price::from("3505.00")),
                None,
                None,
                false,
                None,
            )))
            .unwrap();
        add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));
    }

    tc.client.connect().await.unwrap();

    if streamed_parent_fill {
        ws_state.push_notification(make_subscription_frame(
            &format!("{TEST_SUBACCOUNT}.trades"),
            &json!([trades[0].clone()]),
        ));
        let event = drain_until(
            &mut tc.rx,
            |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_))),
            "Streamed native parent fill before recovery",
        )
        .await;

        let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event else {
            unreachable!();
        };

        assert_eq!(report.trade_id, TradeId::from("fresh-parent-fill"));
        assert_eq!(report.venue_order_id, parent_id);
        assert_eq!(report.last_qty, Quantity::from("0.300"));
    }

    let mass = tc
        .client
        .generate_mass_status(bounded.then_some(1))
        .await
        .unwrap()
        .unwrap();

    if bounded && ancestor_age_ms > 0 {
        let calls = state.trade_history_calls.lock().await;
        assert_eq!(calls.len(), 2);
        assert!(calls[0]["from_timestamp"].as_u64().unwrap() > parent_ms);
        assert!(calls[1]["from_timestamp"].as_u64().unwrap() <= parent_ms - 1_000);
        assert!(mass.lookback_start().unwrap() <= UnixNanos::from((parent_ms - 1_000) * 1_000_000));
    }

    let aliases = tc.client.venue_order_ids(&mass);
    assert_eq!(
        aliases.as_ref().map_or(0, |aliases| aliases.len()),
        usize::from(!cached)
    );
    assert_eq!(
        aliases
            .as_ref()
            .and_then(|aliases| aliases.get(&cid))
            .map(Vec::as_slice),
        (!cached).then_some([parent_id, current_id].as_slice())
    );
    let reports = mass.order_reports();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[&parent_id].order_status, OrderStatus::Canceled);
    assert_eq!(reports[&current_id].client_order_id, Some(cid));
    assert_eq!(reports[&current_id].quantity, Quantity::from("1.000"));
    assert_eq!(
        reports[&current_id].filled_qty,
        Quantity::from(if child_fill { "0.500" } else { "0.300" })
    );
    assert_eq!(
        reports[&current_id].avg_px,
        Some(if child_fill { dec!(3502) } else { dec!(3500) })
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), tc.cache.clone(), None);
    engine.register_client(Box::new(tc.client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, tc.cache.clone(), ExecutionManagerConfig::default()).unwrap();
    let first = manager.reconcile_execution_mass_status(&mass, &engine);
    assert_eq!(
        engine
            .borrow()
            .get_client(&mass.client_id)
            .unwrap()
            .venue_order_ids(&mass),
        None
    );
    let repeated = manager.reconcile_execution_mass_status(&mass, &engine);
    let mut engine = engine.into_inner();
    let client = engine.get_client(&mass.client_id).unwrap();
    client
        .query_order(QueryOrder::new(
            TraderId::from("TRADER-001"),
            Some(mass.client_id),
            StrategyId::from("EXTERNAL"),
            instrument_id,
            cid,
            Some(current_id),
            UUID4::new(),
            UnixNanos::from(9),
            None,
            None,
            None,
        ))
        .unwrap();
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_))),
        "Recovered replacement query report",
    )
    .await;

    let ExecutionEvent::Report(ExecutionReport::Order(mut queried)) = event else {
        unreachable!();
    };

    queried.report_id = reports[&current_id].report_id;
    queried.ts_init = reports[&current_id].ts_init;
    engine
        .get_client_adapter_mut(&mass.client_id)
        .unwrap()
        .disconnect()
        .await
        .unwrap();
    let cache = tc.cache.borrow();
    let order = cache.order(&cid).unwrap();
    assert_eq!(*queried, reports[&current_id]);
    assert!(repeated.events.is_empty());
    assert_eq!(
        first
            .events
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        if child_fill { 2 } else { 1 }
    );
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.venue_order_id(), Some(current_id));
    assert_eq!(order.quantity(), Quantity::from("1.000"));
    assert_eq!(
        order.filled_qty(),
        Quantity::from(if child_fill { "0.500" } else { "0.300" })
    );
    let mut trade_ids = vec![TradeId::from("fresh-parent-fill")];
    if child_fill {
        trade_ids.push(TradeId::from("fresh-current-fill"));
    }

    assert_eq!(order.trade_ids(), trade_ids.iter().collect::<Vec<_>>());
    assert_eq!(
        order.avg_px(),
        Some(if child_fill { dec!(3502) } else { dec!(3500) })
    );
    assert_eq!(
        order.commissions().get(&Currency::USDC()),
        Some(&Money::from(if child_fill {
            "0.08 USDC"
        } else {
            "0.03 USDC"
        }))
    );
}

#[rstest]
#[case::open_root(0)]
#[case::open_middle(1)]
#[case::fork(2)]
#[case::cycle(3)]
#[tokio::test]
async fn test_fresh_cache_replacement_rejects_invalid_head(#[case] scenario: u8) {
    let state = RestState::default();
    let cid = "INVALID-FRESH-CHAIN";
    let mut parent = order_json_with(
        "invalid-parent",
        cid,
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "cancelled",
    );
    let mut current = order_json_with(
        "invalid-current",
        cid,
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    let mut child = order_json_with(
        "invalid-child",
        cid,
        "buy",
        "ETH-PERP",
        1_700_000_003_000,
        "cancelled",
    );
    current["replaced_order_id"] = json!("invalid-parent");
    child["replaced_order_id"] = json!("invalid-current");

    let history = match scenario {
        0 => {
            current["replaced_order_id"] = Value::Null;
            vec![child]
        }
        1 => vec![parent, child],
        2 => {
            child["replaced_order_id"] = json!("invalid-parent");
            vec![parent, child]
        }
        3 => {
            parent["replaced_order_id"] = json!("invalid-current");
            vec![parent]
        }
        _ => unreachable!(),
    };

    *state.open_orders_response.lock().await =
        json!({"orders":[current],"subaccount_id":TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({"orders":history,"pagination":{"count":history.len(),"num_pages":1},"subaccount_id":TEST_SUBACCOUNT});
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc.client.generate_mass_status(None).await;
    tc.client.disconnect().await.unwrap();
    assert_eq!(
        result.unwrap_err().to_string(),
        "Invalid native replacement head in open orders"
    );
    assert_eq!(
        tc.cache.borrow().orders(None, None, None, None, None).len(),
        0
    );
}

#[rstest]
#[case::side("direction", json!("sell"), "Native replacement order side does not match")]
#[case::label("label", json!("ANOTHER-LABEL"), "Native replacement order identity does not match")]
#[case::amount("amount", json!("-1"), "Invalid native replacement amount or filled amount")]
#[tokio::test]
async fn test_fresh_cache_replacement_rejects_invalid_ancestry(
    #[case] field: &str,
    #[case] value: Value,
    #[case] reason: &str,
    #[values(None, Some(10_000_000))] lookback: Option<u64>,
) {
    let state = RestState::default();
    let mut parent = order_json_with(
        "invalid-ancestor",
        "INVALID-ANCESTRY",
        "buy",
        "ETH-PERP",
        1_700_000_001_000,
        "cancelled",
    );
    parent[field] = value;
    let mut current = order_json_with(
        "invalid-successor",
        "INVALID-ANCESTRY",
        "buy",
        "ETH-PERP",
        1_700_000_002_000,
        "open",
    );
    current["replaced_order_id"] = json!("invalid-ancestor");
    *state.open_orders_response.lock().await =
        json!({"orders": [current], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({"orders": [parent], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    let mut tc = build_report_client(state, WsState::default()).await;
    tc.client.connect().await.unwrap();
    let result = tc.client.generate_mass_status(lookback).await;
    tc.client.disconnect().await.unwrap();
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
    assert_eq!(
        tc.cache.borrow().orders(None, None, None, None, None).len(),
        0
    );
}

#[rstest]
#[case::single(0)]
#[case::orders_open(1)]
#[case::orders_history(2)]
#[case::fills(3)]
#[case::positions(4)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_matches_inline(
    #[case] request: u8,
    #[values("valid", "filtered", "malformed", "venue_error")] response: &str,
) {
    let state = RestState::default();
    let order = sample_order_json();
    *state.open_orders_response.lock().await =
        json!({"orders": [order.clone()], "subaccount_id": TEST_SUBACCOUNT});
    *state.order_history_response.lock().await = json!({"orders": [order.clone()], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    *state.get_order_response.lock().await = order;
    *state.trade_history_response.lock().await = json!({"trades": [sample_trade_json("task-fill", "ord-mock-1", "ETH-PERP")], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    *state.positions_response.lock().await = json!({"positions": [sample_position_json("ETH-PERP", "1.23"), sample_position_json("BTC-PERP", "-2.34")], "subaccount_id": TEST_SUBACCOUNT});

    if response == "venue_error" {
        let error = json!({"id": 1, "error": {"code": 11000, "message": "report unavailable"}});
        *state.get_order_response.lock().await = error.clone();
        *state.trigger_orders_response.lock().await = error.clone();
        *state.open_orders_response.lock().await = error.clone();
        *state.order_history_response.lock().await = error.clone();
        *state.trade_history_response.lock().await = error.clone();
        *state.positions_response.lock().await = error;
    } else if response == "malformed" {
        state.get_order_response.lock().await["amount"] = json!("invalid");
        state.open_orders_response.lock().await["orders"][0]["amount"] = json!("invalid");
        state.order_history_response.lock().await["orders"][0]["amount"] = json!("invalid");
        state.trade_history_response.lock().await["trades"][0]["trade_fee"] = json!("invalid");
        state.positions_response.lock().await["positions"][0]["amount"] = json!("invalid");
    }

    let tc = build_report_client(state, WsState::default()).await;

    let filter = if response == "filtered" {
        "SOL-PERP.DERIVE"
    } else {
        "ETH-PERP.DERIVE"
    };

    let instrument_id = InstrumentId::from(filter);
    let inline = request_report_content(&tc.client, request, instrument_id, false).await;
    let worker = request_report_content(&tc.client, request, instrument_id, true).await;
    match (inline, worker) {
        (Ok(inline), Ok(worker)) => {
            assert!(
                matches!(response, "valid" | "filtered")
                    && !(request == 0 && response == "filtered"),
                "single-order instrument mismatch must not report absence",
            );
            assert_eq!(worker, inline);

            if response == "filtered" {
                assert_eq!(worker, json!([]));
            } else {
                assert_eq!(worker.as_array().unwrap().len(), 1);
            }
        }
        (Err(inline), Err(worker)) => {
            assert!(
                matches!(response, "malformed" | "venue_error")
                    || (request == 0 && response == "filtered")
            );
            assert_eq!(format!("{worker:#}"), format!("{inline:#}"));

            if request == 0 && response == "filtered" {
                assert!(
                    format!("{inline:#}")
                        .contains("is for ETH-PERP but report requested SOL-PERP.DERIVE")
                );
            }
        }
        result => panic!("inline and task results differ: {result:?}"),
    }
}

#[rstest]
#[case::single(0)]
#[case::orders(1)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_finalizes_against_current_cache(#[case] request: u8) {
    let tc = build_report_client(RestState::default(), WsState::default()).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    let task = if request == 0 {
        let cmd = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(instrument_id),
            None,
            Some(VenueOrderId::from("ord-mock-1")),
            None,
            None,
            None,
        );

        let task = tc.client.generate_order_status_report_task(&cmd).unwrap();
        ExecutionReportTask {
            collection: task.collection,
            finish: Box::new(move || Ok((task.finish)()?.into_iter().collect::<Vec<_>>())),
        }
    } else {
        tc.client.generate_order_status_reports_task(&cmd).unwrap()
    };

    collect_report_with_borrowed_cache(task.collection, &tc.cache).await;
    let cid = ClientOrderId::from("STRAT-O-1");
    let order = accepted_order(
        build_limit_order(
            instrument_id,
            cid,
            OrderSide::Buy,
            Price::from("3500.00"),
            Quantity::from("1.000"),
        ),
        VenueOrderId::from("ord-mock-1"),
        AccountId::from("DERIVE-001"),
    );
    add_order_to_cache(&tc.cache, order, Some(ClientId::from("DERIVE")));
    let error = (task.finish)().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Derive order binding changed during report collection for STRAT-O-1"
    );
    let retry = request_report_content(&tc.client, request, instrument_id, true)
        .await
        .unwrap();
    assert_eq!(retry.as_array().unwrap().len(), 1);
}

#[rstest]
#[case::cancel(false)]
#[case::discard(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_disposal_preserves_retry(#[case] completed: bool) {
    let state = RestState::default();
    *state.trade_history_response.lock().await = json!({"trades": [sample_trade_json("retry-fill", "ord-mock-1", "ETH-PERP")], "pagination": {"count": 1, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    let tc = build_report_client(state.clone(), WsState::default()).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let response = state.trade_history_response.lock().await;
    let task = tc.client.generate_fill_reports_task(&cmd).unwrap();
    let worker = tokio::spawn(task.collection);
    wait_until(
        || {
            let calls = state.trade_history_calls.clone();
            async move { calls.lock().await.len() == 1 }
        },
        "fill collection reaches venue",
    )
    .await;

    if completed {
        drop(response);
        worker.await.unwrap();
        drop(task.finish);
    } else {
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(response);
        assert_eq!(
            (task.finish)().unwrap_err().to_string(),
            "report collection stopped without a result"
        );
    }

    let retry = finish_report_task(tc.client.generate_fill_reports_task(&cmd).unwrap())
        .await
        .unwrap();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].trade_id, TradeId::from("retry-fill"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_uses_instrument_update_during_collection() {
    let state = RestState::default();
    let mut tc = build_report_client(state.clone(), WsState::default()).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        None,
        Some(VenueOrderId::from("ord-mock-1")),
        None,
        None,
        None,
    );

    let response = state.get_order_response.lock().await;
    let task = tc.client.generate_order_status_report_task(&cmd).unwrap();
    let worker = tokio::spawn(task.collection);
    wait_until(
        || {
            let calls = state.get_order_calls.clone();
            async move { calls.lock().await.len() == 1 }
        },
        "order collection reaches venue",
    )
    .await;

    let mut definition: DeriveInstrument =
        serde_json::from_value(sample_instrument_json()).unwrap();
    definition.tick_size = dec!(0.0001);
    definition.amount_step = dec!(0.00001);
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    tc.client.on_instrument(instrument);
    drop(response);
    worker.await.unwrap();
    let report = (task.finish)().unwrap().unwrap();
    assert_eq!(report.price, Some(Price::from("3500.0000")));
    assert_eq!(report.quantity, Quantity::from("1.00000"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_deduplicates_fill_delivered_after_collection() {
    let state = RestState::default();
    let ws_state = WsState::default();
    let shared = sample_trade_json("task-shared-fill", "ord-1", "ETH-PERP");
    let fresh = sample_trade_json("task-fresh-fill", "ord-2", "ETH-PERP");
    *state.trade_history_response.lock().await = json!({"trades": [shared.clone(), fresh], "pagination": {"count": 2, "num_pages": 1}, "subaccount_id": TEST_SUBACCOUNT});
    let mut tc = build_report_client(state, ws_state.clone()).await;
    tc.client.connect().await.unwrap();
    drain_initial_account_state(&mut tc).await;

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("ETH-PERP.DERIVE")),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let task = tc.client.generate_fill_reports_task(&cmd).unwrap();
    tokio::spawn(task.collection).await.unwrap();
    ws_state.push_notification(make_subscription_frame(
        &format!("{TEST_SUBACCOUNT}.trades"),
        &json!([shared]),
    ));
    let event = drain_until(
        &mut tc.rx,
        |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_))),
        "fill delivered before report acceptance",
    )
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!()
    };

    assert_eq!(fill.trade_id, TradeId::from("task-shared-fill"));
    let reports = (task.finish)().unwrap();
    let retry = tc.client.generate_fill_reports(cmd).await.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].trade_id, TradeId::from("task-fresh-fill"));
    assert_eq!(
        report_content(serde_json::to_value(reports).unwrap()),
        report_content(serde_json::to_value(retry).unwrap())
    );
    tc.client.disconnect().await.unwrap();
}

async fn request_report_content(
    client: &DeriveExecutionClient,
    request: u8,
    instrument_id: InstrumentId,
    owned: bool,
) -> anyhow::Result<Value> {
    let now = UnixNanos::from(1_700_000_004_000_000_000);

    let value = match request {
        0 => {
            let cmd = GenerateOrderStatusReport::new(
                UUID4::new(),
                now,
                Some(instrument_id),
                None,
                Some(VenueOrderId::from("ord-mock-1")),
                None,
                None,
                None,
            );

            let report = report_result(
                owned.then(|| client.generate_order_status_report_task(&cmd).unwrap()),
                client.generate_order_status_report(&cmd),
            )
            .await?;

            serde_json::to_value(report.into_iter().collect::<Vec<_>>())?
        }
        1 | 2 => {
            let cmd = GenerateOrderStatusReports::new(
                UUID4::new(),
                now,
                request == 1,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            );

            let reports = report_result(
                owned.then(|| client.generate_order_status_reports_task(&cmd).unwrap()),
                client.generate_order_status_reports(&cmd),
            )
            .await?;

            serde_json::to_value(reports)?
        }
        3 => {
            let cmd = GenerateFillReports::new(
                UUID4::new(),
                now,
                Some(instrument_id),
                Some(VenueOrderId::from(
                    if instrument_id.symbol.as_str() == "SOL-PERP" {
                        "excluded-order"
                    } else {
                        "ord-mock-1"
                    },
                )),
                Some(UnixNanos::from(1_700_000_000_000_000_000)),
                Some(now),
                None,
                None,
                None,
            );

            let reports = report_result(
                owned.then(|| client.generate_fill_reports_task(&cmd).unwrap()),
                client.generate_fill_reports(cmd),
            )
            .await?;

            serde_json::to_value(reports)?
        }
        4 => {
            let cmd = GeneratePositionStatusReports::new(
                UUID4::new(),
                now,
                Some(instrument_id),
                None,
                None,
                None,
                None,
                None,
            );

            let reports = report_result(
                owned.then(|| client.generate_position_status_reports_task(&cmd).unwrap()),
                client.generate_position_status_reports(&cmd),
            )
            .await?;

            serde_json::to_value(reports)?
        }
        _ => unreachable!(),
    };

    Ok(report_content(value))
}

fn report_content(mut value: Value) -> Value {
    for report in value.as_array_mut().unwrap() {
        let report = report.as_object_mut().unwrap();
        if report["type"] == "PositionStatusReport" {
            assert_eq!(report["ts_last"], report["ts_init"]);
            report.insert("ts_last".to_string(), json!(0));
        }

        report.remove("report_id");
        report.remove("ts_init");
    }

    value
}

async fn finish_report_task<T: 'static>(task: ExecutionReportTask<T>) -> anyhow::Result<T> {
    let core_thread = std::thread::current().id();

    tokio::spawn(async move {
        assert_ne!(std::thread::current().id(), core_thread);
        task.collection.await;
    })
    .await
    .unwrap();

    assert_eq!(std::thread::current().id(), core_thread);
    (task.finish)()
}

async fn report_result<T: 'static>(
    task: Option<ExecutionReportTask<T>>,
    inline: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match task {
        Some(task) => finish_report_task(task).await,
        None => inline.await,
    }
}

#[expect(
    clippy::await_holding_refcell_ref,
    reason = "the cache borrow proves worker collection does not access core-thread state"
)]
async fn collect_report_with_borrowed_cache(
    collection: impl std::future::Future<Output = ()> + Send + 'static,
    cache: &RefCell<Cache>,
) {
    let cache_borrow = cache.borrow_mut();

    tokio::spawn(collection).await.unwrap();
    drop(cache_borrow);
}
