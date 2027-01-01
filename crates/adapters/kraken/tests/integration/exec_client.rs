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

//! Integration tests for the Kraken execution client.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{
        Query, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::Response,
    routing::{any, get},
};
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    clock::{Clock, VirtualClock},
    live::runner::{get_exec_event_sender, replace_exec_event_sender, set_exec_event_sender},
    messages::{
        ExecutionEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, ExecutionReport, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryOrder, SubmitOrder, SubmitOrderList,
        },
    },
    msgbus::{self, MessagingSwitchboard, stubs::get_any_saving_handler},
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_kraken::{
    common::{
        consts::{KRAKEN_CLIENT_ID, KRAKEN_VENUE},
        enums::{KrakenEnvironment, KrakenOrderType, KrakenProductType},
        parse::{parse_spot_instrument, parse_tokenized_instrument, truncate_cl_ord_id},
    },
    config::{KrakenDataClientConfig, KrakenExecutionClientConfig},
    execution::{KrakenFuturesExecutionClient, KrakenSpotExecutionClient},
    http::spot::models::{AssetPairInfo, AssetPairsResponse, KrakenResponse},
    websocket::{
        dispatch::{OrderIdentity, WsDispatchState},
        spot_v2::{
            client::KrakenSpotWebSocketClient, messages::KrakenWsExecutionData,
            parse::parse_ws_fill_report,
        },
    },
};
use nautilus_live::{
    ExecutionClientCore,
    manager::{ExecutionManager, ExecutionManagerConfig},
    testing::{
        ExecutionHarness, RoutedKind,
        invariants::{assert_filled_qty, assert_order_status, assert_tracked_used_events},
    },
};
use nautilus_model::{
    accounts::{AccountAny, CashAccount, MarginAccount},
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderDenied, OrderEventAny, OrderEventType, OrderFilled,
        OrderPendingCancel, OrderRejected, OrderSubmitted, OrderTriggered,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId,
        Symbol, TradeId, TraderId, VenueOrderId,
    },
    instruments::{CurrencyPair, Instrument, InstrumentAny},
    orders::{
        LimitOrder, Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs,
    },
    position::Position,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_network::http::HttpClient;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::common::{
    CAPTURED_LIMIT_ORDER_ID, CAPTURED_MARKET_ORDER_ID, CAPTURED_STOP_ORDER_ID,
    captured_snapshot_frames, captured_spot_frames, dispatch_spot_frames, usdc_eur_pair,
};

#[derive(Clone, Copy, Debug, Default)]
enum SingleCancelResponse {
    #[default]
    Success,
    AmbiguousFailure,
    AuthenticationFailure(StatusCode),
    NonOrderApiError,
    StructuredReject,
    /// Answers with this JSON body.
    Body(&'static str),
}

#[derive(Clone, Copy, Debug, Default)]
enum BatchCancelResponse {
    #[default]
    Success,
    WholeFailure,
    Mixed,
    /// The venue rejects the item it echoes by `LONG_CLIENT_ORDER_ID` alone.
    RejectedByClientOrderId,
    /// Answers with this JSON body.
    Body(&'static str),
}

#[derive(Clone, Copy, Debug, Default)]
enum OrderCommandResponse {
    #[default]
    Success,
    AmbiguousFailure,
    StructuredReject,
    UnknownStatus,
    IocWouldNotExecute,
    /// Answers with this JSON body.
    Body(&'static str),
}

#[derive(Clone, Copy, Debug, Default)]
enum BatchSubmitResponse {
    #[default]
    Success,
    WholeFailure,
    Mixed,
    UnknownStatus,
    /// Answers each request with the next of these JSON bodies.
    Bodies([&'static str; 2]),
}

#[derive(Clone, Copy, Debug, Default)]
struct CommandResponses {
    submit: OrderCommandResponse,
    modify: OrderCommandResponse,
    batch_submit: BatchSubmitResponse,
    single_cancel: SingleCancelResponse,
    batch_cancel: BatchCancelResponse,
    cancel_all: BatchCancelResponse,
}

#[derive(Clone)]
struct TestServerState {
    command_responses: Arc<tokio::sync::Mutex<CommandResponses>>,
    submit_request_count: Arc<AtomicUsize>,
    modify_request_count: Arc<AtomicUsize>,
    batch_submit_request_count: Arc<AtomicUsize>,
    ws_batch_submit_request_count: Arc<AtomicUsize>,
    cancel_request_count: Arc<AtomicUsize>,
    batch_cancel_request_count: Arc<AtomicUsize>,
    cancel_all_request_count: Arc<AtomicUsize>,
    /// Last raw body posted to a batch-cancel endpoint, for asserting the submitted IDs.
    last_batch_cancel_body: Arc<tokio::sync::Mutex<Option<String>>>,
    collection_request_ts: Arc<tokio::sync::Mutex<Option<UnixNanos>>>,
    /// The path, query and body of each futures send, edit and cancel request and each spot amend
    /// request, in order.
    command_requests: Arc<tokio::sync::Mutex<Vec<String>>>,
    orders_status_response: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Served by `/derivatives/api/v3/orders/status` one per request, ahead of the override.
    orders_status_sequence: Arc<tokio::sync::Mutex<VecDeque<String>>>,
    orders_status_request_body: Arc<tokio::sync::Mutex<Option<String>>>,
    fills_response: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/derivatives/api/v3/openorders` returns this JSON.
    futures_open_orders_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/0/private/OpenOrders` returns this JSON instead of `http_open_orders.json`.
    spot_open_orders_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/0/private/Balance` returns this JSON instead of `http_spot_balance.json`.
    spot_balance_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Served by `/derivatives/api/v3/openorders` one per request, ahead of the override.
    futures_open_orders_sequence: Arc<tokio::sync::Mutex<VecDeque<String>>>,
    /// When set, `/derivatives/api/v3/openpositions` returns this JSON.
    futures_open_positions_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/api/history/v3/orders` returns this JSON; otherwise an empty page.
    futures_order_history_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/api/history/v3/orders` answers with this status instead of `200 OK`.
    futures_order_history_status: Arc<tokio::sync::Mutex<Option<StatusCode>>>,
    /// When set, `/0/private/OpenPositions` returns this JSON.
    spot_open_positions_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/0/private/TradesHistory` returns this JSON once, then empty pages.
    trades_history_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When true, the `TradesHistory` override is served on every request instead of once,
    /// mimicking a venue that never returns an empty page.
    trades_history_repeat: Arc<AtomicBool>,
    /// Counts `/0/private/TradesHistory` requests, so a test can assert the exact page count.
    trades_history_request_count: Arc<AtomicUsize>,
    /// When set, `/0/private/QueryTrades` returns this JSON.
    query_trades_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Counts `/0/private/QueryTrades` requests.
    query_trades_request_count: Arc<AtomicUsize>,
    /// When set, `/0/private/ClosedOrders` returns this JSON once, then empty pages.
    closed_orders_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When true, the `ClosedOrders` override is served on every request instead of once.
    closed_orders_repeat: Arc<AtomicBool>,
    /// Counts `/0/private/ClosedOrders` requests, so a test can assert the exact page count.
    closed_orders_request_count: Arc<AtomicUsize>,
    /// Counts WebSocket connections, so a test can wait for the client to reconnect.
    ws_connection_count: Arc<AtomicUsize>,
    ws_fills_subscription_count: Arc<AtomicUsize>,
    /// The params of each executions subscribe the server received, without the token.
    ws_execution_subscriptions: Arc<std::sync::Mutex<Vec<Value>>>,
    /// Errors `/0/private/GetWebSocketsToken` answers with, one per request, ahead of a token.
    ws_token_errors: Arc<tokio::sync::Mutex<VecDeque<&'static str>>>,
    /// Counts `/0/private/GetWebSocketsToken` requests.
    ws_token_request_count: Arc<AtomicUsize>,
    /// When set, every executions subscribe asking for `snap_orders` gets this message on its
    /// socket before any later message, as Kraken answers with its open-orders snapshot first.
    ws_executions_snapshot: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Each order the server received over the WebSocket: the params of an `add_order`, without the
    /// token, and every order of a `batch_add`.
    ws_submit_requests: Arc<std::sync::Mutex<Vec<Value>>>,
    /// The params of each `amend_order` the server received, without the token.
    ws_amend_requests: Arc<std::sync::Mutex<Vec<Value>>>,
    /// Pushes a message to each connected WebSocket; `WS_DROP` drops the connection instead.
    ws_message_tx: tokio::sync::broadcast::Sender<String>,
    /// Keyed by request path: the next request to that path pushes the message to each connected
    /// WebSocket and answers only once the message is released, or with `500` when no release
    /// comes, so a test never runs an ordering it did not establish.
    ws_message_before_response: Arc<tokio::sync::Mutex<HashMap<String, HeldMessage>>>,
}

/// A message the mock pushes to each connected WebSocket, and the receiver that releases the
/// response it holds back meanwhile.
type HeldMessage = (String, tokio::sync::oneshot::Receiver<()>);

const SPOT_OPEN_ORDERS_PATH: &str = "/0/private/OpenOrders";
const SPOT_BALANCE_PATH: &str = "/0/private/Balance";
const SPOT_CANCEL_ORDER_PATH: &str = "/0/private/CancelOrder";
const SPOT_WS_TOKEN_PATH: &str = "/0/private/GetWebSocketsToken";

/// Holds the next response to `path` until `released` fires, and pushes `message` to each
/// connected WebSocket when the request arrives.
async fn hold_response_for_message(
    state: &TestServerState,
    path: &str,
    message: String,
    released: tokio::sync::oneshot::Receiver<()>,
) {
    state
        .ws_message_before_response
        .lock()
        .await
        .insert(path.to_string(), (message, released));
}

/// Waits until the server has received `count` executions subscribes. A socket carries the
/// snapshot it answers a subscribe with ahead of every message pushed after the wait.
async fn wait_for_executions_subscriptions(state: &TestServerState, count: usize) {
    wait_until_async(
        || async { state.ws_execution_subscriptions.lock().unwrap().len() >= count },
        Duration::from_secs(5),
    )
    .await;
}

/// The `ws_message_tx` message that makes the server drop its WebSocket connections.
const WS_DROP: &str = "drop";

/// Outlasts the first wait before the client repeats a failed token request, at most 1.25 s.
const TOKEN_RETRY_MARGIN: Duration = Duration::from_millis(1_600);

/// Drops the client's WebSocket once it has subscribed to executions, and waits until it has
/// subscribed again. The subscription it replays asks for the open-orders snapshot, which the mock
/// answers with `snapshot` ahead of every message pushed after the wait.
async fn reconnect_with_snapshot(state: &TestServerState, snapshot: String) {
    wait_for_executions_subscriptions(state, 1).await;
    *state.ws_executions_snapshot.lock().await = Some(snapshot);
    state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    wait_for_executions_subscriptions(state, 2).await;
}

/// Drops the client's WebSocket once it has subscribed to executions, and waits until the token
/// request it makes on the new connection has been answered with the first of `errors`.
async fn reconnect_with_token_errors(state: &TestServerState, errors: &[&'static str]) {
    wait_for_executions_subscriptions(state, 1).await;
    state.ws_token_errors.lock().await.extend(errors);
    state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    wait_for_count(&state.ws_token_request_count, 2).await;
}

impl Default for TestServerState {
    fn default() -> Self {
        let (ws_message_tx, _) = tokio::sync::broadcast::channel(8);

        Self {
            command_responses: Arc::new(tokio::sync::Mutex::new(CommandResponses::default())),
            spot_open_positions_json: Arc::new(tokio::sync::Mutex::new(None)),
            trades_history_json: Arc::new(tokio::sync::Mutex::new(None)),
            trades_history_repeat: Arc::new(AtomicBool::new(false)),
            trades_history_request_count: Arc::new(AtomicUsize::new(0)),
            query_trades_json: Arc::new(tokio::sync::Mutex::new(None)),
            query_trades_request_count: Arc::new(AtomicUsize::new(0)),
            closed_orders_json: Arc::new(tokio::sync::Mutex::new(None)),
            closed_orders_repeat: Arc::new(AtomicBool::new(false)),
            closed_orders_request_count: Arc::new(AtomicUsize::new(0)),
            ws_connection_count: Arc::new(AtomicUsize::new(0)),
            ws_fills_subscription_count: Arc::new(AtomicUsize::new(0)),
            ws_execution_subscriptions: Arc::new(std::sync::Mutex::new(Vec::new())),
            ws_token_errors: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            ws_token_request_count: Arc::new(AtomicUsize::new(0)),
            ws_executions_snapshot: Arc::new(tokio::sync::Mutex::new(None)),
            ws_submit_requests: Arc::new(std::sync::Mutex::new(Vec::new())),
            ws_amend_requests: Arc::new(std::sync::Mutex::new(Vec::new())),
            submit_request_count: Arc::new(AtomicUsize::new(0)),
            modify_request_count: Arc::new(AtomicUsize::new(0)),
            batch_submit_request_count: Arc::new(AtomicUsize::new(0)),
            ws_batch_submit_request_count: Arc::new(AtomicUsize::new(0)),
            cancel_request_count: Arc::new(AtomicUsize::new(0)),
            batch_cancel_request_count: Arc::new(AtomicUsize::new(0)),
            cancel_all_request_count: Arc::new(AtomicUsize::new(0)),
            last_batch_cancel_body: Arc::new(tokio::sync::Mutex::new(None)),
            collection_request_ts: Arc::new(tokio::sync::Mutex::new(None)),
            command_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            orders_status_response: Arc::new(tokio::sync::Mutex::new(None)),
            orders_status_sequence: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            orders_status_request_body: Arc::new(tokio::sync::Mutex::new(None)),
            fills_response: Arc::new(tokio::sync::Mutex::new(None)),
            futures_open_orders_json: Arc::new(tokio::sync::Mutex::new(None)),
            spot_open_orders_json: Arc::new(tokio::sync::Mutex::new(None)),
            spot_balance_json: Arc::new(tokio::sync::Mutex::new(None)),
            futures_open_orders_sequence: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            futures_open_positions_json: Arc::new(tokio::sync::Mutex::new(None)),
            futures_order_history_json: Arc::new(tokio::sync::Mutex::new(None)),
            futures_order_history_status: Arc::new(tokio::sync::Mutex::new(None)),
            ws_message_tx,
            ws_message_before_response: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }
}

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_test_data(filename: &str) -> String {
    std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|e| panic!("failed to read {filename}: {e}"))
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: TestServerState) {
    let mut ws_message_rx = state.ws_message_tx.subscribe();
    state.ws_connection_count.fetch_add(1, Ordering::Relaxed);

    loop {
        let message = tokio::select! {
            message = socket.recv() => {
                let Some(Ok(message)) = message else { break };
                message
            }
            message = ws_message_rx.recv() => {
                let Ok(message) = message else { continue };
                if message == WS_DROP {
                    break;
                }
                if socket.send(Message::Text(message.into())).await.is_err() {
                    break;
                }
                continue;
            }
        };

        match message {
            Message::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if handle_socket_command(&mut socket, &state, &payload)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Message::Ping(data) => {
                let sent = socket.send(Message::Pong(data)).await;
                if sent.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

async fn handle_socket_command(
    socket: &mut WebSocket,
    state: &TestServerState,
    payload: &Value,
) -> Result<(), axum::Error> {
    let method = payload.get("method").and_then(Value::as_str);
    let executions_subscribe =
        method == Some("subscribe") && payload["params"]["channel"] == "executions";
    if executions_subscribe {
        let mut params = payload["params"].clone();
        params.as_object_mut().unwrap().remove("token");
        state
            .ws_execution_subscriptions
            .lock()
            .unwrap()
            .push(params);
    }

    if payload["event"] == "subscribe" && payload["feed"] == "fills" {
        state
            .ws_fills_subscription_count
            .fetch_add(1, Ordering::Relaxed);
    }

    if method == Some("batch_add") {
        state
            .ws_batch_submit_request_count
            .fetch_add(1, Ordering::Relaxed);
    }

    if let Some(reply) = ws_reply(payload, state) {
        socket.send(Message::Text(reply.to_string().into())).await?;
    }

    if executions_subscribe && payload["params"]["snap_orders"] == true {
        let snapshot = state.ws_executions_snapshot.lock().await.clone();
        if let Some(snapshot) = snapshot {
            socket.send(Message::Text(snapshot.into())).await?;
        }
    }

    Ok(())
}

const SPOT_WS_VENUE_ORDER_ID: &str = "OWSADD-12345-ACCEPT";

fn ws_reply(payload: &Value, state: &TestServerState) -> Option<Value> {
    if payload.get("event").and_then(Value::as_str) == Some("challenge") {
        return Some(json!({
            "event": "challenge",
            "message": "server-challenge",
        }));
    }

    if payload.get("method").and_then(Value::as_str) == Some("amend_order") {
        let mut params = payload["params"].clone();
        params.as_object_mut().unwrap().remove("token");
        state.ws_amend_requests.lock().unwrap().push(params);

        return Some(json!({
            "method": "amend_order",
            "req_id": payload["req_id"],
            "success": true,
            "result": {
                "amend_id": "TTW6PD-RC36L-ZZSWNU",
                "order_id": payload["params"]["order_id"],
            },
            "time_in": "2026-05-05T10:00:00.123Z",
            "time_out": "2026-05-05T10:00:00.125Z",
        }));
    }

    if payload.get("method").and_then(Value::as_str) == Some("add_order") {
        let mut params = payload["params"].clone();
        params.as_object_mut().unwrap().remove("token");
        state.ws_submit_requests.lock().unwrap().push(params);

        return Some(json!({
            "method": "add_order",
            "req_id": payload["req_id"],
            "success": true,
            "result": {
                "order_id": SPOT_WS_VENUE_ORDER_ID,
                "cl_ord_id": payload["params"]["cl_ord_id"],
            },
            "time_in": "2026-05-05T10:00:00.123Z",
            "time_out": "2026-05-05T10:00:00.125Z",
        }));
    }

    // Kraken's documented shape: one result per order, in request order, without `success`
    if payload.get("method").and_then(Value::as_str) == Some("batch_add") {
        let orders = payload["params"]["orders"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let result: Vec<Value> = (0..orders.len())
            .map(|index| json!({"order_id": spot_ws_batch_venue_order_id(index)}))
            .collect();
        state.ws_submit_requests.lock().unwrap().extend(orders);

        return Some(json!({
            "method": "batch_add",
            "req_id": payload["req_id"],
            "success": true,
            "result": result,
            "time_in": "2026-05-05T10:00:00.123Z",
            "time_out": "2026-05-05T10:00:00.125Z",
        }));
    }

    None
}

fn spot_ws_batch_venue_order_id(index: usize) -> String {
    format!("OWSBAT-{index:05}-ACCEPT")
}

async fn handle_http_request(State(state): State<TestServerState>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let req = if matches!(
        path.as_str(),
        "/derivatives/api/v3/sendorder"
            | "/derivatives/api/v3/editorder"
            | "/derivatives/api/v3/cancelorder"
            | "/0/private/AmendOrder"
    ) {
        let (parts, body) = req.into_parts();
        let body = to_bytes(body, 1024 * 1024).await.unwrap();
        state.command_requests.lock().await.push(format!(
            "{path} {} {}",
            parts.uri.query().unwrap_or_default(),
            String::from_utf8_lossy(&body)
        ));
        Request::from_parts(parts, Body::from(body))
    } else {
        req
    };

    if matches!(
        path.as_str(),
        "/derivatives/api/v3/openorders" | "/0/private/OpenOrders"
    ) {
        *state.collection_request_ts.lock().await = Some(get_atomic_clock_realtime().get_time_ns());
    }

    let held = state
        .ws_message_before_response
        .lock()
        .await
        .remove(path.as_str());

    if let Some((message, released)) = held {
        state.ws_message_tx.send(message).unwrap();

        if !matches!(
            tokio::time::timeout(Duration::from_secs(5), released).await,
            Ok(Ok(()))
        ) {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from(format!(
                    "held message before {path} not released"
                )))
                .unwrap();
        }
    }

    match path.as_str() {
        "/health" => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("OK"))
            .unwrap(),
        "/derivatives/api/v3/instruments" => {
            let mut data: Value =
                serde_json::from_str(&load_test_data("http_futures_instruments.json")).unwrap();

            if !cfg!(feature = "high-precision") {
                data["instruments"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|instrument| instrument["symbol"] != "PF_PEPEUSD");
            }

            json_response(data.to_string())
        }
        "/derivatives/api/v3/accounts" => {
            json_response(r#"{"result":"success","accounts":{}}"#.to_string())
        }
        "/derivatives/api/v3/openorders" => {
            if let Some(response) = state.futures_open_orders_sequence.lock().await.pop_front() {
                return json_response(response);
            }

            let response = state.futures_open_orders_json.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| r#"{"result":"success","openOrders":[]}"#.to_string()),
            )
        }
        "/derivatives/api/v3/orders/status" => {
            let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
            *state.orders_status_request_body.lock().await =
                Some(String::from_utf8_lossy(&body).to_string());

            if let Some(response) = state.orders_status_sequence.lock().await.pop_front() {
                return json_response(response);
            }

            let response = state.orders_status_response.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| r#"{"result":"success","orders":[]}"#.to_string()),
            )
        }
        "/derivatives/api/v3/openpositions" => {
            let response = state.futures_open_positions_json.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| r#"{"result":"success","openPositions":[]}"#.to_string()),
            )
        }
        "/derivatives/api/v3/fills" => {
            let response = state.fills_response.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| r#"{"result":"success","fills":[]}"#.to_string()),
            )
        }
        "/api/history/v3/orders" => {
            let body = state
                .futures_order_history_json
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| r#"{"elements":[]}"#.to_string());

            match *state.futures_order_history_status.lock().await {
                Some(status) => Response::builder()
                    .status(status)
                    .body(Body::from(body))
                    .unwrap(),
                None => json_response(body),
            }
        }
        "/derivatives/api/v3/sendorder" => {
            state.submit_request_count.fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.submit {
                OrderCommandResponse::Success => json_response(
                    r#"{"result":"success","sendStatus":{"status":"placed","order_id":"F-SUBMIT"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::AmbiguousFailure => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("submit failed"))
                    .unwrap(),
                OrderCommandResponse::StructuredReject => json_response(
                    r#"{"result":"error","error":"insufficientAvailableFunds","sendStatus":{"status":"insufficientAvailableFunds"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::UnknownStatus => json_response(
                    r#"{"result":"success","sendStatus":{"status":"processing","order_id":"F-SUBMIT"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::IocWouldNotExecute => json_response(
                    r#"{"result":"success","sendStatus":{"status":"iocWouldNotExecute"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/derivatives/api/v3/editorder" => {
            state.modify_request_count.fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.modify {
                OrderCommandResponse::Success => json_response(
                    r#"{"result":"success","editStatus":{"status":"edited","order_id":"F-MODIFY"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::AmbiguousFailure => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("modify failed"))
                    .unwrap(),
                OrderCommandResponse::StructuredReject => json_response(
                    r#"{"result":"error","editStatus":{"status":"notFound","order_id":"F-MODIFY"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::UnknownStatus
                | OrderCommandResponse::IocWouldNotExecute => json_response(
                    r#"{"result":"success","editStatus":{"status":"processing","order_id":"F-MODIFY"}}"#
                        .to_string(),
                ),
                OrderCommandResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/derivatives/api/v3/cancelorder" => {
            state.cancel_request_count.fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.single_cancel {
                SingleCancelResponse::Success => json_response(
                    r#"{"result":"success","cancelStatus":{"status":"cancelled","order_id":"V-SINGLE"}}"#
                        .to_string(),
                ),
                SingleCancelResponse::AuthenticationFailure(status) => Response::builder()
                    .status(status)
                    .body(Body::from("authentication refused"))
                    .unwrap(),
                SingleCancelResponse::AmbiguousFailure => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("cancel failed"))
                    .unwrap(),
                SingleCancelResponse::NonOrderApiError => Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .body(Body::from("rate limit exceeded"))
                    .unwrap(),
                SingleCancelResponse::StructuredReject => json_response(
                    r#"{"result":"error","cancelStatus":{"status":"notFound","order_id":"V-SINGLE"}}"#
                        .to_string(),
                ),
                SingleCancelResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/derivatives/api/v3/batchorder" => {
            let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
            if String::from_utf8_lossy(&body).contains(r#""order":"send""#) {
                let index = state
                    .batch_submit_request_count
                    .fetch_add(1, Ordering::Relaxed);

                return match state.command_responses.lock().await.batch_submit {
                    BatchSubmitResponse::Success => json_response(
                        r#"{"result":"success","batchStatus":[{"order_tag":"0","status":"placed","order_id":"F-BATCH-0"},{"order_tag":"1","status":"placed","order_id":"F-BATCH-1"}]}"#
                            .to_string(),
                    ),
                    BatchSubmitResponse::WholeFailure => Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("batch submit failed"))
                        .unwrap(),
                    BatchSubmitResponse::Mixed => json_response(
                        r#"{"result":"success","batchStatus":[{"order_tag":"1","status":"insufficientAvailableFunds"},{"order_tag":"0","status":"placed","order_id":"F-BATCH-0"}]}"#
                            .to_string(),
                    ),
                    BatchSubmitResponse::UnknownStatus => json_response(
                        r#"{"result":"success","batchStatus":[{"order_tag":"0","status":"processing"},{"order_tag":"1","status":"processing"}]}"#
                            .to_string(),
                    ),
                    BatchSubmitResponse::Bodies(bodies) => json_response(bodies[index].to_string()),
                };
            }

            state
                .batch_cancel_request_count
                .fetch_add(1, Ordering::Relaxed);
            *state.last_batch_cancel_body.lock().await =
                Some(String::from_utf8_lossy(&body).to_string());

            match state.command_responses.lock().await.batch_cancel {
                BatchCancelResponse::Success => json_response(
                    r#"{"result":"success","batchStatus":[{"orderId":"V-BATCH-1","status":"cancelled"},{"orderId":"V-BATCH-2","status":"cancelled"}]}"#
                        .to_string(),
                ),
                BatchCancelResponse::WholeFailure => json_response(
                    r#"{"result":"error","error":"batch failed","batchStatus":[]}"#.to_string(),
                ),
                BatchCancelResponse::Mixed => json_response(
                    r#"{"result":"success","batchStatus":[{"orderId":"V-BATCH-OK","status":"cancelled"},{"orderId":"V-BATCH-REJECT","status":"notFound"}]}"#
                        .to_string(),
                ),
                BatchCancelResponse::RejectedByClientOrderId => json_response(format!(
                    r#"{{"result":"success","batchStatus":[{{"cliOrdId":"{LONG_CLIENT_ORDER_ID}","status":"notFound"}}]}}"#
                )),
                BatchCancelResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/derivatives/api/v3/cancelallorders" => {
            state
                .cancel_all_request_count
                .fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.cancel_all {
                BatchCancelResponse::Success
                | BatchCancelResponse::Mixed
                | BatchCancelResponse::RejectedByClientOrderId => json_response(
                    r#"{"result":"success","cancelStatus":{"status":"cancelled","cancelledOrders":[]}}"#
                        .to_string(),
                ),
                BatchCancelResponse::WholeFailure => json_response(
                    r#"{"result":"error","cancelStatus":{"status":"noOrdersToCancel","cancelledOrders":[]}}"#
                        .to_string(),
                ),
                BatchCancelResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/0/public/AssetPairs" => {
            let query =
                Query::<HashMap<String, String>>::try_from_uri(req.uri()).unwrap_or_default();

            match query.get("aclass_base").map(String::as_str) {
                Some("tokenized_asset") => {
                    json_response(load_test_data("http_asset_pairs_tokenized.json"))
                }
                _ => {
                    // The order and trade fixtures also reference ETHUSDT, so the listing has to
                    // carry it for every report to resolve to an instrument.
                    let mut data: serde_json::Value =
                        serde_json::from_str(&load_test_data("http_asset_pairs.json")).unwrap();
                    let mut eth = data["result"]["XBTUSDT"].clone();
                    eth["altname"] = serde_json::json!("ETHUSDT");
                    eth["wsname"] = serde_json::json!("ETH/USDT");
                    eth["base"] = serde_json::json!("ETH");
                    eth["quote"] = serde_json::json!("USDT");
                    data["result"]["ETHUSDT"] = eth;
                    // The captured conditional order rows are on USDC/EUR
                    let mut usdc = data["result"]["XBTUSDT"].clone();
                    usdc["altname"] = serde_json::json!("USDCEUR");
                    usdc["wsname"] = serde_json::json!("USDC/EUR");
                    usdc["base"] = serde_json::json!("USDC");
                    usdc["quote"] = serde_json::json!("ZEUR");
                    usdc["pair_decimals"] = serde_json::json!(4);
                    usdc["lot_decimals"] = serde_json::json!(8);
                    usdc["tick_size"] = serde_json::json!("0.0001");
                    usdc["ordermin"] = serde_json::json!("5");
                    data["result"]["USDCEUR"] = usdc;
                    json_response(data.to_string())
                }
            }
        }
        "/0/private/TradeVolume" => json_response(
            r#"{"error":[],"result":{"fees":{"XBTUSDT":{"fee":"0.2900"},"ETHUSDT":{"fee":"0.2900"},"AAPLZUSD.EQ":{"fee":"0.1900"}},"fees_maker":{"XBTUSDT":{"fee":"0.1700"},"ETHUSDT":{"fee":"0.1700"},"AAPLZUSD.EQ":{"fee":"0.0300"}}}}"#
                .to_string(),
        ),
        SPOT_WS_TOKEN_PATH => {
            state.ws_token_request_count.fetch_add(1, Ordering::Relaxed);
            let error = state.ws_token_errors.lock().await.pop_front();
            json_response(match error {
                Some(error) => json!({"error": [error], "result": {}}).to_string(),
                None => r#"{"error":[],"result":{"token":"TEST-TOKEN","expires":900}}"#.to_string(),
            })
        }
        "/0/private/OpenOrders" => {
            let response = state.spot_open_orders_json.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| load_test_data("http_open_orders.json")),
            )
        }
        "/0/private/ClosedOrders" => {
            state
                .closed_orders_request_count
                .fetch_add(1, Ordering::Relaxed);

            {
                let mut guard = state.closed_orders_json.lock().await;
                if state.closed_orders_repeat.load(Ordering::Relaxed) {
                    if let Some(json) = guard.clone() {
                        return json_response(json);
                    }
                } else if let Some(json) = guard.take() {
                    // Serve once, then empty pages so the caller's pagination terminates.
                    *guard = Some(r#"{"error":[],"result":{"closed":{},"count":0}}"#.to_string());
                    return json_response(json);
                }
            }

            json_response(r#"{"error":[],"result":{"closed":{},"count":0}}"#.to_string())
        }
        "/0/private/TradesHistory" => {
            state
                .trades_history_request_count
                .fetch_add(1, Ordering::Relaxed);

            {
                let mut guard = state.trades_history_json.lock().await;
                if state.trades_history_repeat.load(Ordering::Relaxed) {
                    if let Some(json) = guard.clone() {
                        return json_response(json);
                    }
                } else if let Some(json) = guard.take() {
                    // Serve once, then empty pages so the caller's pagination terminates.
                    *guard = Some(r#"{"error":[],"result":{"trades":{},"count":0}}"#.to_string());
                    return json_response(json);
                }
            }

            let mut value: Value =
                serde_json::from_str(&load_test_data("http_trades_history.json")).unwrap();
            value["result"]["trades"] = json!({});
            value["result"]["count"] = json!(0);
            json_response(value.to_string())
        }
        "/0/private/QueryTrades" => {
            state
                .query_trades_request_count
                .fetch_add(1, Ordering::Relaxed);
            let response = state.query_trades_json.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| r#"{"error":[],"result":{}}"#.to_string()),
            )
        }
        "/0/private/OpenPositions" => {
            let response = state.spot_open_positions_json.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| r#"{"error":[],"result":{}}"#.to_string()),
            )
        }
        "/0/private/TradeBalance" => {
            json_response(load_test_data("http_spot_trade_balance.json"))
        }
        "/0/private/Balance" => {
            let response = state.spot_balance_json.lock().await;
            json_response(
                response
                    .clone()
                    .unwrap_or_else(|| load_test_data("http_spot_balance.json")),
            )
        }
        "/0/private/BalanceEx" => json_response(load_test_data("http_spot_balance_ex.json")),
        "/0/private/AddOrder" => {
            state.submit_request_count.fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.submit {
                OrderCommandResponse::Success => {
                    json_response(r#"{"error":[],"result":{"txid":["S-SUBMIT"]}}"#.to_string())
                }
                OrderCommandResponse::AmbiguousFailure => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("submit failed"))
                    .unwrap(),
                OrderCommandResponse::StructuredReject => {
                    json_response(r#"{"error":["EOrder:Insufficient funds"]}"#.to_string())
                }
                OrderCommandResponse::UnknownStatus | OrderCommandResponse::IocWouldNotExecute => {
                    json_response(r#"{"error":[],"result":{"txid":[]}}"#.to_string())
                }
                OrderCommandResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/0/private/AmendOrder" => {
            state.modify_request_count.fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.modify {
                OrderCommandResponse::Success => {
                    json_response(r#"{"error":[],"result":{"amend_id":"S-MODIFY"}}"#.to_string())
                }
                OrderCommandResponse::AmbiguousFailure => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("modify failed"))
                    .unwrap(),
                OrderCommandResponse::StructuredReject => {
                    json_response(r#"{"error":["EOrder:Unknown order"]}"#.to_string())
                }
                OrderCommandResponse::UnknownStatus | OrderCommandResponse::IocWouldNotExecute => {
                    json_response(r#"{"error":[],"result":{}}"#.to_string())
                }
                OrderCommandResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/0/private/AddOrderBatch" => {
            let index = state
                .batch_submit_request_count
                .fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.batch_submit {
                BatchSubmitResponse::Success => json_response(
                    r#"{"error":[],"result":{"orders":[{"txid":"S-BATCH-0"},{"txid":"S-BATCH-1"}]}}"#
                        .to_string(),
                ),
                BatchSubmitResponse::WholeFailure => {
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("batch submit failed"))
                        .unwrap()
                }
                BatchSubmitResponse::Mixed => json_response(
                    r#"{"error":[],"result":{"orders":[{"txid":"S-BATCH-0"},{"error":"EOrder:Insufficient funds"}]}}"#
                        .to_string(),
                ),
                BatchSubmitResponse::UnknownStatus => json_response(
                    r#"{"error":[],"result":{"orders":[{},{}]}}"#.to_string(),
                ),
                BatchSubmitResponse::Bodies(bodies) => json_response(bodies[index].to_string()),
            }
        }
        "/0/private/CancelOrder" => {
            state.cancel_request_count.fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.single_cancel {
                SingleCancelResponse::Success => {
                    json_response(r#"{"error":[],"result":{"count":1}}"#.to_string())
                }
                SingleCancelResponse::AuthenticationFailure(status) => Response::builder()
                    .status(status)
                    .body(Body::from("authentication refused"))
                    .unwrap(),
                SingleCancelResponse::AmbiguousFailure => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("cancel failed"))
                    .unwrap(),
                SingleCancelResponse::NonOrderApiError => {
                    json_response(r#"{"error":["EAPI:Rate limit exceeded"]}"#.to_string())
                }
                SingleCancelResponse::StructuredReject => {
                    json_response(r#"{"error":["EOrder:Unknown order"]}"#.to_string())
                }
                SingleCancelResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/0/private/CancelOrderBatch" => {
            state
                .batch_cancel_request_count
                .fetch_add(1, Ordering::Relaxed);

            let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
            *state.last_batch_cancel_body.lock().await =
                Some(String::from_utf8_lossy(&body).to_string());

            match state.command_responses.lock().await.batch_cancel {
                BatchCancelResponse::Success | BatchCancelResponse::RejectedByClientOrderId => {
                    json_response(r#"{"error":[],"result":{"count":2}}"#.to_string())
                }
                BatchCancelResponse::WholeFailure => {
                    json_response(r#"{"error":["EOrder:Batch failed"]}"#.to_string())
                }
                BatchCancelResponse::Mixed => {
                    json_response(r#"{"error":[],"result":{"count":1}}"#.to_string())
                }
                BatchCancelResponse::Body(body) => json_response(body.to_string()),
            }
        }
        "/0/private/CancelAll" => {
            state
                .cancel_all_request_count
                .fetch_add(1, Ordering::Relaxed);

            match state.command_responses.lock().await.cancel_all {
                BatchCancelResponse::Success
                | BatchCancelResponse::Mixed
                | BatchCancelResponse::RejectedByClientOrderId => {
                    json_response(r#"{"error":[],"result":{"count":1}}"#.to_string())
                }
                BatchCancelResponse::WholeFailure => {
                    json_response(r#"{"error":["EOrder:Cancel all failed"]}"#.to_string())
                }
                BatchCancelResponse::Body(body) => json_response(body.to_string()),
            }
        }
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("not found"))
            .unwrap(),
    }
}

fn json_response(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/ws", get(handle_ws_upgrade))
        .fallback(any(handle_http_request))
        .with_state(state)
}

async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::default();
    let router = create_test_router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr).await;

    Ok((addr, state))
}

async fn wait_for_server(addr: SocketAddr) {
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

fn create_test_exec_config(addr: SocketAddr) -> KrakenExecutionClientConfig {
    KrakenExecutionClientConfig {
        account_id: test_account_id(),
        api_key: "test_key".into(),
        api_secret: "c2VjcmV0".into(),
        product_type: KrakenProductType::Futures,
        environment: KrakenEnvironment::Live,
        base_url: Some(format!("http://{addr}")),
        ws_url: Some(format!("ws://{addr}/ws")),
        timeout_secs: 2,
        ..Default::default()
    }
}

fn create_test_spot_exec_config(addr: SocketAddr) -> KrakenExecutionClientConfig {
    KrakenExecutionClientConfig {
        account_id: test_account_id(),
        api_key: "test_key".into(),
        api_secret: "c2VjcmV0".into(),
        product_type: KrakenProductType::Spot,
        environment: KrakenEnvironment::Live,
        base_url: Some(format!("http://{addr}")),
        ws_url: Some(format!("ws://{addr}/ws")),
        timeout_secs: 2,
        spot_account_type: AccountType::Cash,
        use_ws_trade: false,
        ..Default::default()
    }
}

fn create_test_execution_client(
    addr: SocketAddr,
) -> (
    KrakenFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_exec_config(addr);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = KrakenFuturesExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    (client, rx, cache)
}

/// Builds a spot client whose request rate is not throttled.
///
/// The pagination cap test issues one request per page, which the default rate limit would make
/// far too slow to run in CI.
fn create_unthrottled_spot_execution_client(
    addr: SocketAddr,
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Cash,
        None,
        cache.clone(),
    );

    let config = KrakenExecutionClientConfig {
        max_requests_per_second: Some(100_000),
        ..create_test_spot_exec_config(addr)
    };

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    (client, rx, cache)
}

fn create_test_spot_execution_client(
    addr: SocketAddr,
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_spot_execution_client_with(addr, |_| {})
}

/// As [`create_test_spot_execution_client`], with `configure` applied to the config.
fn create_test_spot_execution_client_with(
    addr: SocketAddr,
    configure: impl FnOnce(&mut KrakenExecutionClientConfig),
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Cash,
        None,
        cache.clone(),
    );

    let mut config = create_test_spot_exec_config(addr);
    configure(&mut config);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    (client, rx, cache)
}

/// Builds a spot client in margin mode with no default leverage, which is the configuration that
/// submits unleveraged orders while `OpenPositions` reports leveraged positions only.
fn create_test_spot_margin_execution_client(
    addr: SocketAddr,
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = KrakenExecutionClientConfig {
        spot_account_type: AccountType::Margin,
        default_leverage: None,
        ..create_test_spot_exec_config(addr)
    };

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    (client, rx, cache)
}

/// Builds an unstarted spot client for a config, for assertions that need no event stream.
///
/// `set_exec_event_sender` can only be called once per thread, so a test comparing several
/// configurations cannot go through the started-client helpers.
fn unstarted_spot_client(
    addr: SocketAddr,
    account_type: AccountType,
    configure: impl FnOnce(&mut KrakenExecutionClientConfig),
) -> KrakenSpotExecutionClient {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        account_type,
        None,
        cache,
    );

    let mut config = create_test_spot_exec_config(addr);
    configure(&mut config);

    KrakenSpotExecutionClient::new(core, config).unwrap()
}

/// Builds a started spot client that derives position reports from wallet balances.
fn create_test_spot_wallet_execution_client(
    addr: SocketAddr,
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_spot_wallet_execution_client_with(addr, |_| {})
}

/// As [`create_test_spot_wallet_execution_client`], with `configure` applied to the config.
fn create_test_spot_wallet_execution_client_with(
    addr: SocketAddr,
    configure: impl FnOnce(&mut KrakenExecutionClientConfig),
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Cash,
        None,
        cache.clone(),
    );

    let mut config = KrakenExecutionClientConfig {
        use_spot_position_reports: true,
        ..create_test_spot_exec_config(addr)
    };

    configure(&mut config);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    (client, rx, cache)
}

fn xbtusd_spot_instrument() -> (InstrumentId, InstrumentAny) {
    let instrument_id = InstrumentId::from("XBT/USD.KRAKEN");
    let instrument = InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new("XXBTZUSD"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USD())
            .price_precision(1)
            .size_precision(8)
            .price_increment(Price::from("0.1"))
            .size_increment(Quantity::from("0.00000001"))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap(),
    );
    (instrument_id, instrument)
}

async fn connected_client_with_command_responses(
    responses: CommandResponses,
) -> (
    KrakenFuturesExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    TestServerState,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.command_responses.lock().await = responses;

    let (mut client, rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache);
    client.connect().await.unwrap();

    (client, rx, cache, state)
}

async fn connected_spot_client_with_command_responses(
    responses: CommandResponses,
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    TestServerState,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.command_responses.lock().await = responses;

    let (mut client, rx, cache) = create_test_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    (client, rx, cache, state)
}

fn spot_trades_json(pairs: &[&str]) -> String {
    let entries: Vec<String> = pairs
        .iter()
        .enumerate()
        .map(|(i, pair)| {
            format!(
                r#""TTRADE-{i}":{{"ordertxid":"O26VBY-ISGAE-JP5TLU","postxid":"TKH2SE-M7IF5-CFI7LT","pair":"{pair}","time":1688585840.8921,"type":"buy","ordertype":"limit","price":"29500.50","cost":"14750.25","fee":"23.60","vol":"0.50000000","margin":"0.00000","misc":"","trade_id":{i},"maker":true,"ledgers":["L4UESK-KG3EQ-BJM7HJ"]}}"#
            )
        })
        .collect();

    format!(
        r#"{{"error":[],"result":{{"trades":{{{}}},"count":{}}}}}"#,
        entries.join(","),
        pairs.len()
    )
}

fn spot_closed_orders_json(pairs: &[&str]) -> String {
    let entries: Vec<String> = pairs
        .iter()
        .enumerate()
        .map(|(i, pair)| {
            format!(
                r#""OCLOSED-{i}":{{"refid":null,"userref":0,"status":"closed","reason":"User requested","opentm":1688583840.8648,"closetm":1688590000.5432,"starttm":0,"expiretm":0,"descr":{{"pair":"{pair}","type":"buy","ordertype":"limit","price":"29500.0","price2":"0","leverage":"none","order":"buy 0.50000000 {pair} @ limit 29500.0","close":""}},"vol":"0.50000000","vol_exec":"0.50000000","cost":"14750.00000","fee":"22.12500","price":"29500.0","stopprice":"0.00000","limitprice":"0.00000","misc":"","oflags":""}}"#
            )
        })
        .collect();

    format!(
        r#"{{"error":[],"result":{{"closed":{{{}}},"count":{}}}}}"#,
        entries.join(","),
        pairs.len()
    )
}

fn spot_trades_json_with_unparsable_vol(pair: &str) -> String {
    format!(
        r#"{{"error":[],"result":{{"trades":{{"TTRADE-BAD":{{"ordertxid":"O26VBY-ISGAE-JP5TLU","postxid":"TKH2SE-M7IF5-CFI7LT","pair":"{pair}","time":1688585840.8921,"type":"buy","ordertype":"limit","price":"29500.50","cost":"14750.25","fee":"23.60","vol":"not_a_number","margin":"0.00000","misc":"","trade_id":1,"maker":true,"ledgers":["L4UESK-KG3EQ-BJM7HJ"]}}}},"count":1}}}}"#
    )
}

/// A historical row that cannot be parsed makes the bounded set incomplete.
///
/// The guide counts a required row that cannot be parsed or mapped as incomplete, the same as an
/// unresolved instrument.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_incomplete_when_historical_fill_unparsable() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    // Control: the same row with a parsable volume reports complete, so the flag below is driven
    // by the parse failure rather than by the row being rejected for some other reason.
    *state.trades_history_json.lock().await = Some(spot_trades_json(&["XBTUSDT"]));
    let control = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert!(control.reports_complete());
    let control_fills: usize = control.fill_reports().values().map(Vec::len).sum();
    assert_eq!(control_fills, 1);

    *state.trades_history_json.lock().await = Some(spot_trades_json_with_unparsable_vol("XBTUSDT"));
    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot.reports_complete(),
        "an unparsable historical row must mark the bounded set incomplete"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 0);
}

/// A cached unleveraged spot position must survive a bulk read that cannot report it.
///
/// Under `spot_account_type=Margin` the only source is Kraken `OpenPositions`, which reports
/// leveraged positions only. Reporting the cached position FLAT because it is absent there asserts
/// a close the venue never confirmed, and the engine acts on that by fabricating a fill.
#[rstest]
#[tokio::test]
async fn test_spot_margin_bulk_reports_leave_an_unleveraged_cached_position_alone() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (client, _rx, cache) = create_test_spot_margin_execution_client(addr);

    let (instrument_id, instrument) = xbtusd_spot_instrument();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    // An unleveraged buy, which `OpenPositions` never returns.
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.5"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-SPOT-001")),
        Some(PositionId::from("P-SPOT-001")),
        Some(Price::from("29500.0")),
        Some(Quantity::from("0.5")),
        Some(LiquiditySide::Taker),
        Some(Money::from("1 USD")),
        None,
        Some(test_account_id()),
    );
    let position = Position::new(&instrument, fill.into());
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let reports = client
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

    assert!(
        reports.is_empty(),
        "an empty `OpenPositions` must not report the cached spot position flat: {reports:?}"
    );
}

/// The startup mass status must not invent a FLAT for a cached position either.
///
/// The sweep ran from two call sites; the periodic one is covered above, this is the startup one.
/// It also pins the configuration the omission matters in: with a lookback declared, the engine
/// projects a closing fill for an instrument carrying no position report as order-only, so the
/// cached position keeps its quantity and its realized PnL. That is the shared engine's documented
/// behavior for a missing report, and it is why absence must not be reported as FLAT here.
#[rstest]
#[tokio::test]
async fn test_spot_margin_startup_mass_status_adds_no_synthetic_flat() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_margin_execution_client(addr);
    add_test_spot_account_to_cache(&cache);

    let (instrument_id, instrument) = xbtusd_spot_instrument();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.5"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-STARTUP-001")),
        Some(PositionId::from("P-STARTUP-001")),
        Some(Price::from("29500.0")),
        Some(Quantity::from("0.5")),
        Some(LiquiditySide::Taker),
        Some(Money::from("1 USD")),
        None,
        Some(test_account_id()),
    );
    let position = Position::new(&instrument, fill.into());
    let cached_qty = position.quantity;
    let cached_realized = position.realized_pnl;
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        mass_status.position_reports().is_empty(),
        "an empty `OpenPositions` must not put a synthetic FLAT in the startup mass status: {:?}",
        mass_status.position_reports()
    );
    assert!(
        mass_status.lookback_start().is_some(),
        "the window must be declared, which is what makes an omitted report order-only"
    );

    let cache_ref = cache.borrow();
    let cached = cache_ref
        .position(&position.id)
        .expect("the cached position must survive the read");
    assert_eq!(cached.quantity, cached_qty);
    assert_eq!(cached.realized_pnl, cached_realized);
}

/// Bulk position coverage must follow what the wallet read can actually report.
///
/// The read enumerates only pairs quoted in `spot_positions_quote_currency`, so coverage is
/// per-instrument rather than per-mode. Claiming it for every instrument would let an absent
/// report force-close a holding the read could never have reported.
#[rstest]
#[tokio::test]
async fn test_spot_bulk_position_coverage_follows_the_wallet_read() {
    let (addr, _state) = start_test_server().await.unwrap();

    // Connected, so the instruments cache holds the listing the read would enumerate.
    let (mut wallet, _rx, cache) = create_test_spot_wallet_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    wallet.connect().await.unwrap();

    assert!(
        wallet.provides_bulk_position_coverage(InstrumentId::from("BTC/USDT.KRAKEN")),
        "a pair quoted in the configured currency is enumerated by the read"
    );
    assert!(
        !wallet.provides_bulk_position_coverage(InstrumentId::from("AAPLx/USD.KRAKEN")),
        "a pair quoted in anything else is skipped by the read, so its absence proves nothing"
    );
    assert!(
        !wallet.provides_bulk_position_coverage(InstrumentId::from("SOL/USDT.KRAKEN")),
        "an instrument the listing does not hold cannot be reported either"
    );

    // The two modes that report nothing the engine could read as flat.
    let margin = unstarted_spot_client(addr, AccountType::Margin, |config| {
        config.spot_account_type = AccountType::Margin;
        config.default_leverage = None;
    });

    assert!(
        !margin.provides_bulk_position_coverage(InstrumentId::from("BTC/USDT.KRAKEN")),
        "margin mode reads `OpenPositions`, which omits unleveraged holdings"
    );

    let cash = unstarted_spot_client(addr, AccountType::Cash, |_| {});
    assert!(
        !cash.provides_bulk_position_coverage(InstrumentId::from("BTC/USDT.KRAKEN")),
        "cash mode without `use_spot_position_reports` reports no positions at all"
    );
}

const EMPTY_SPOT_OPEN_ORDERS: &str = r#"{"error":[],"result":{"open":{}}}"#;
const CACHED_SELL_TXID: &str = "OCLOSE-AAAAA-AAAAAA";

fn spot_balance_json(rows: &[(&str, &str)]) -> String {
    let entries: Vec<String> = rows
        .iter()
        .map(|(key, amount)| format!(r#""{key}":"{amount}""#))
        .collect();
    format!(r#"{{"error":[],"result":{{{}}}}}"#, entries.join(","))
}

/// One open XBTUSDT order on `side` at the venue in Kraken status `status`.
fn spot_open_order_json(side: OrderSide, status: &str) -> String {
    let mut value: Value = serde_json::from_str(&load_test_data("http_open_orders.json")).unwrap();
    let mut order = value["result"]["open"]["O26VBY-ISGAE-JP5TLU"].clone();
    order["status"] = json!(status);
    order["descr"]["type"] = json!(match side {
        OrderSide::Sell => "sell",
        _ => "buy",
    });
    value["result"]["open"] = json!({ "OOPEN-BBBBB-BBBBBB": order });
    value.to_string()
}

/// One filled XBTUSDT SELL in `ClosedOrders`, under `txid`.
fn spot_closed_sell_json(txid: &str) -> String {
    let mut value: Value = serde_json::from_str(&spot_closed_orders_json(&["XBTUSDT"])).unwrap();
    let mut order = value["result"]["closed"]["OCLOSED-0"].clone();
    order["descr"]["type"] = json!("sell");
    value["result"]["closed"] = json!({ txid: order });
    value.to_string()
}

fn asset_pair_definition(fixture: &str, pair: &str) -> AssetPairInfo {
    let response: KrakenResponse<AssetPairsResponse> =
        serde_json::from_str(&load_test_data(fixture)).unwrap();
    response.result.unwrap()[pair].clone()
}

/// `BTC/USDT` as the adapter parses it, so the engine and HTTP caches agree on precision.
fn btcusdt_spot_instrument() -> InstrumentAny {
    let definition = asset_pair_definition("http_asset_pairs.json", "XBTUSDT");
    parse_spot_instrument(
        "XBTUSDT",
        &definition,
        UnixNanos::default(),
        UnixNanos::default(),
    )
    .unwrap()
}

fn aaplx_usd_tokenized_instrument() -> InstrumentAny {
    let definition = asset_pair_definition("http_asset_pairs_tokenized.json", "AAPLxUSD");
    parse_tokenized_instrument(
        "AAPLxUSD",
        &definition,
        UnixNanos::default(),
        UnixNanos::default(),
    )
    .unwrap()
}

/// Caches a netting position of 0.5 on `instrument` for the test strategy, opened by one filled
/// order at 29000 with a 2.90 commission in the quote currency.
fn add_retained_spot_position(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    account_id: AccountId,
    side: OrderSide,
) -> Position {
    let strategy_id = test_strategy_id();
    let position_id = PositionId::from(format!("{}-{strategy_id}", instrument.id()));
    let quantity = Quantity::from_decimal_dp(dec!(0.5), instrument.size_precision()).unwrap();
    let opening = OrderTestBuilder::new(OrderType::Market)
        .trader_id(test_trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-OPEN"))
        .side(side)
        .quantity(quantity)
        .build();
    let fill = TestOrderEventStubs::filled(
        &opening,
        instrument,
        Some(TradeId::from("T-OPEN")),
        Some(position_id),
        Some(Price::from_decimal_dp(dec!(29000.0), instrument.price_precision()).unwrap()),
        Some(quantity),
        Some(LiquiditySide::Taker),
        Some(Money::from_decimal(dec!(2.90), instrument.quote_currency()).unwrap()),
        Some(UnixNanos::from(1_000_000_000)),
        Some(account_id),
    );
    let accepted = TestOrderEventStubs::accepted(
        &opening,
        account_id,
        VenueOrderId::from("OOPEN-AAAAA-AAAAAA"),
    );
    let position = Position::new(instrument, fill.clone().into());
    let mut cache = cache.borrow_mut();
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_order(opening, None, Some(*KRAKEN_CLIENT_ID), false)
        .unwrap();
    cache.update_order(&accepted).unwrap();
    cache.update_order(&fill).unwrap();
    position
}

/// Caches `BTC/USDT` in the engine and a retained LONG on it for the test account.
fn add_retained_btcusdt_long(cache: &Rc<RefCell<Cache>>) -> InstrumentId {
    let instrument = btcusdt_spot_instrument();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    add_retained_spot_position(cache, &instrument, test_account_id(), OrderSide::Buy);
    instrument.id()
}

/// Starts the mock venue with no open orders and an unconnected wallet client whose engine cache
/// holds the account.
async fn wallet_startup_client(
    configure: impl FnOnce(&mut KrakenExecutionClientConfig),
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    TestServerState,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.spot_open_orders_json.lock().await = Some(EMPTY_SPOT_OPEN_ORDERS.to_string());
    let (client, rx, cache) = create_test_spot_wallet_execution_client_with(addr, configure);
    add_test_spot_account_to_cache(&cache);
    (client, rx, cache, state)
}

async fn connect_and_generate_mass_status(
    client: &mut KrakenSpotExecutionClient,
) -> anyhow::Result<ExecutionMassStatus> {
    client.connect().await.unwrap();
    Ok(client
        .generate_mass_status(Some(60))
        .await?
        .expect("mass status available"))
}

/// Runs the startup mass status over `balance` with a retained `BTC/USDT` LONG.
async fn wallet_startup_mass_status(
    balance: &[(&str, &str)],
) -> (ExecutionMassStatus, InstrumentId) {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument_id = add_retained_btcusdt_long(&cache);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(balance));

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();
    (mass_status, instrument_id)
}

fn assert_flat_report(mass_status: &ExecutionMassStatus, instrument_id: InstrumentId) {
    let reports = mass_status.position_reports();
    let reports = reports
        .get(&instrument_id)
        .unwrap_or_else(|| panic!("no position report for {instrument_id}: {reports:?}"));
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = &reports[0];
    assert_eq!(report.account_id, test_account_id());
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.position_side, PositionSide::Flat);
    assert_eq!(report.quantity, Quantity::zero(8));
    assert_eq!(report.signed_decimal_qty, Decimal::ZERO);
    assert_eq!(report.avg_px_open, None);
    assert_eq!(report.venue_position_id, None);
    assert_eq!(report.ts_last, report.ts_init);
}

fn assert_no_position_report(mass_status: &ExecutionMassStatus, instrument_id: InstrumentId) {
    let reports = mass_status.position_reports();
    assert!(
        !reports.contains_key(&instrument_id),
        "unexpected position report for {instrument_id}: {reports:?}"
    );
}

/// What the startup wallet read reports for the retained `BTC/USDT` LONG.
#[derive(Clone, Copy, Debug)]
enum WalletOutcome {
    Flat,
    Long(&'static str),
    NoReport,
}

fn assert_wallet_outcome(
    mass_status: &ExecutionMassStatus,
    instrument_id: InstrumentId,
    expected: WalletOutcome,
) {
    match expected {
        WalletOutcome::Flat => assert_flat_report(mass_status, instrument_id),
        WalletOutcome::NoReport => assert_no_position_report(mass_status, instrument_id),
        WalletOutcome::Long(quantity) => {
            let reports = mass_status.position_reports();
            let reports = &reports[&instrument_id];
            assert_eq!(reports.len(), 1, "{reports:?}");
            assert_eq!(reports[0].position_side, PositionSide::Long);
            assert_eq!(reports[0].quantity, Quantity::from(quantity));
        }
    }
}

/// A cached LONG is reported FLAT when its base rounds to zero at the instrument's size
/// precision, whether the row is absent, zero or dust, and LONG while the wallet holds a lot.
#[rstest]
#[case::held(&[("XXBT", "0.5")], WalletOutcome::Long("0.50000000"))]
#[case::absent(&[("ZUSD", "1.0")], WalletOutcome::Flat)]
#[case::listed_zero(&[("XXBT", "0.0000000000")], WalletOutcome::Flat)]
#[case::dust_below_half(&[("XXBT", "0.000000004")], WalletOutcome::Flat)]
#[case::dust_exactly_half(&[("XXBT", "0.000000005")], WalletOutcome::Flat)]
#[case::dust_above_half(&[("XXBT", "0.000000006")], WalletOutcome::Long("0.00000001"))]
#[case::empty_balance(&[], WalletOutcome::Flat)]
#[tokio::test]
async fn test_spot_startup_flat_report_follows_the_wallet_balance(
    #[case] balance: &[(&str, &str)],
    #[case] expected: WalletOutcome,
) {
    let (mass_status, instrument_id) = wallet_startup_mass_status(balance).await;

    assert_wallet_outcome(&mass_status, instrument_id, expected);
}

/// Every spelling of the base counts toward the holding, so no FLAT goes out while the spellings
/// together hold a lot.
#[rstest]
#[case::nonzero_then_zero(&[("XXBT", "0.5"), ("XBT", "0")], WalletOutcome::Long("0.50000000"))]
#[case::zero_then_nonzero(&[("XBT", "0"), ("XXBT", "0.5")], WalletOutcome::Long("0.50000000"))]
#[case::nonzero_then_dust(&[("XBT", "0.5"), ("XXBT", "0.000000004")], WalletOutcome::NoReport)]
#[tokio::test]
async fn test_spot_startup_flat_report_reads_every_spelling_of_the_base(
    #[case] balance: &[(&str, &str)],
    #[case] expected: WalletOutcome,
) {
    let (mass_status, instrument_id) = wallet_startup_mass_status(balance).await;

    assert_wallet_outcome(&mass_status, instrument_id, expected);
}

/// Suffixed, staked and term-staked rows of the base count toward the holding, summed with the
/// base row before rounding, so they withhold the FLAT unless the sum is dust.
#[rstest]
#[case::xbt_f_held(&[("XBT.F", "0.5")], WalletOutcome::NoReport)]
#[case::xxbt_f_held(&[("XXBT.F", "0.5")], WalletOutcome::NoReport)]
#[case::staked_held(&[("XBT.S", "0.5")], WalletOutcome::NoReport)]
#[case::staked_term_held(&[("XBT21.S", "0.5")], WalletOutcome::NoReport)]
#[case::suffixed_dust(&[("XBT.F", "0.000000004")], WalletOutcome::Flat)]
#[case::split_dust_sums_to_a_lot(
    &[("XXBT", "0.000000004"), ("XBT.F", "0.000000004")],
    WalletOutcome::NoReport
)]
#[tokio::test]
async fn test_spot_startup_flat_report_respects_suffixed_balances(
    #[case] balance: &[(&str, &str)],
    #[case] expected: WalletOutcome,
) {
    let (mass_status, instrument_id) = wallet_startup_mass_status(balance).await;

    assert_wallet_outcome(&mass_status, instrument_id, expected);
}

/// A row that counts toward the base of a retained position must parse and be non-negative, or
/// the startup read fails, since the FLAT decision for that position rests on it.
#[rstest]
#[case::base(&[("XXBT", "abc")], "XXBT")]
#[case::suffixed(&[("XBT.F", "abc")], "XBT.F")]
#[case::staked_term(&[("XBT21.S", "abc")], "XBT21.S")]
#[case::negative_suffixed(&[("XBT.F", "-0.5")], "XBT.F")]
#[case::negative_offsets_held(&[("XXBT", "0.5"), ("XBT.F", "-0.5")], "XBT.F")]
#[tokio::test]
async fn test_spot_startup_fails_on_an_invalid_balance_of_a_retained_base(
    #[case] balance: &[(&str, &str)],
    #[case] key: &str,
) {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    add_retained_btcusdt_long(&cache);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(balance));

    let error = connect_and_generate_mass_status(&mut client)
        .await
        .expect_err("an invalid balance of a retained base must fail the startup read");

    assert!(format!("{error:#}").contains(key), "{error:#}");
}

/// An invalid row that no FLAT decision rests on keeps being skipped: a row of an asset no
/// instrument covers, or of a covered base with no retained position.
#[rstest]
#[case::fee_credit(&[("KFEE", "abc")], true)]
#[case::base_without_position(&[("XXBT", "abc")], false)]
#[case::negative_suffixed_without_position(&[("XBT.F", "-0.5")], false)]
#[tokio::test]
async fn test_spot_startup_skips_an_invalid_balance_no_flat_rests_on(
    #[case] balance: &[(&str, &str)],
    #[case] retained: bool,
) {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument_id = if retained {
        add_retained_btcusdt_long(&cache)
    } else {
        btcusdt_spot_instrument().id()
    };

    *state.spot_balance_json.lock().await = Some(spot_balance_json(balance));

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();
    if retained {
        assert_flat_report(&mass_status, instrument_id);
    } else {
        assert_no_position_report(&mass_status, instrument_id);
    }
}

/// A failed `Balance` read fails the startup mass status, so no FLAT goes out on it.
#[rstest]
#[tokio::test]
async fn test_spot_startup_failed_balance_read_reports_nothing() {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    add_retained_btcusdt_long(&cache);
    *state.spot_balance_json.lock().await =
        Some(r#"{"error":["EGeneral:Internal error"]}"#.to_string());

    let result = connect_and_generate_mass_status(&mut client).await;

    assert!(result.is_err(), "{result:?}");
}

/// Where an order on the instrument stands when the startup reads run.
#[derive(Clone, Copy, Debug)]
enum Placement {
    /// In `OpenOrders`, in this Kraken status.
    Venue(&'static str),
    CachedUnreported,
    CachedReportedFilled,
    CachedInflight,
}

/// A SELL on the instrument the startup reads show working, or a cached SELL they cannot place,
/// withholds the FLAT. A cached SELL they report filled, and a BUY in any of those places, do not.
#[rstest]
#[case::open_venue_sell(OrderSide::Sell, Placement::Venue("open"), WalletOutcome::NoReport)]
#[case::pending_venue_sell(OrderSide::Sell, Placement::Venue("pending"), WalletOutcome::NoReport)]
#[case::cached_sell_without_report(
    OrderSide::Sell,
    Placement::CachedUnreported,
    WalletOutcome::NoReport
)]
#[case::cached_sell_reported_filled(
    OrderSide::Sell,
    Placement::CachedReportedFilled,
    WalletOutcome::Flat
)]
#[case::cached_inflight_sell(OrderSide::Sell, Placement::CachedInflight, WalletOutcome::NoReport)]
#[case::open_venue_buy(OrderSide::Buy, Placement::Venue("open"), WalletOutcome::Flat)]
#[case::cached_buy_without_report(OrderSide::Buy, Placement::CachedUnreported, WalletOutcome::Flat)]
#[case::cached_inflight_buy(OrderSide::Buy, Placement::CachedInflight, WalletOutcome::Flat)]
#[tokio::test]
async fn test_spot_startup_withholds_flat_for_an_unplaced_sell(
    #[case] side: OrderSide,
    #[case] placement: Placement,
    #[case] expected: WalletOutcome,
) {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument_id = add_retained_btcusdt_long(&cache);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(&[("ZUSD", "1.0")]));

    match placement {
        Placement::Venue(status) => {
            *state.spot_open_orders_json.lock().await = Some(spot_open_order_json(side, status));
        }
        Placement::CachedUnreported | Placement::CachedReportedFilled => {
            let order = add_spot_limit_order_with_side_to_cache(
                &cache,
                ClientOrderId::from("O-CACHED"),
                instrument_id,
                side,
            );
            mark_cached_order_submitted(&cache, &order);
            set_venue_order_id_on_cached_order(&cache, &order, CACHED_SELL_TXID);

            if matches!(placement, Placement::CachedReportedFilled) {
                *state.closed_orders_json.lock().await =
                    Some(spot_closed_sell_json(CACHED_SELL_TXID));
            }
        }
        Placement::CachedInflight => {
            let order = add_spot_limit_order_with_side_to_cache(
                &cache,
                ClientOrderId::from("O-CACHED"),
                instrument_id,
                side,
            );
            mark_cached_order_submitted(&cache, &order);
        }
    }

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();

    assert_wallet_outcome(&mass_status, instrument_id, expected);
}

/// A covered instrument missing from the engine cache gets no FLAT, since the engine would stop
/// startup on its report.
#[rstest]
#[tokio::test]
async fn test_spot_startup_withholds_flat_for_an_instrument_missing_from_cache() {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument = btcusdt_spot_instrument();
    add_retained_spot_position(&cache, &instrument, test_account_id(), OrderSide::Buy);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(&[("ZUSD", "1.0")]));

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();

    assert_no_position_report(&mass_status, instrument.id());
    assert!(client.provides_bulk_position_coverage(instrument.id()));
}

/// A cached position, or its absence, outside what the startup FLAT may cover.
#[derive(Clone, Copy, Debug)]
enum FlatScope {
    NoCachedPosition,
    OtherAccount,
    OutsideQuoteFilter,
    WalletReportsDisabled,
    Tokenized,
}

/// Startup FLATs are limited to this account's cached open positions on instruments the wallet
/// read covers, excluding tokenized assets, whose rows are not parsed for the decision.
#[rstest]
#[case::no_cached_position(FlatScope::NoCachedPosition)]
#[case::other_account(FlatScope::OtherAccount)]
#[case::outside_quote_filter(FlatScope::OutsideQuoteFilter)]
#[case::wallet_reports_disabled(FlatScope::WalletReportsDisabled)]
#[case::tokenized(FlatScope::Tokenized)]
#[tokio::test]
async fn test_spot_startup_flat_report_is_scoped_to_cached_covered_positions(
    #[case] scope: FlatScope,
) {
    let (mut client, _rx, cache, state) = wallet_startup_client(|config| match scope {
        FlatScope::OutsideQuoteFilter | FlatScope::Tokenized => {
            config.spot_positions_quote_currency = "USD".to_string();
        }
        FlatScope::WalletReportsDisabled => config.use_spot_position_reports = false,
        FlatScope::NoCachedPosition | FlatScope::OtherAccount => {}
    })
    .await;

    let balance: &[(&str, &str)] = match scope {
        FlatScope::Tokenized => &[("ZUSD", "1.0"), ("AAPLx", "abc")],
        _ => &[("ZUSD", "1.0")],
    };

    *state.spot_balance_json.lock().await = Some(spot_balance_json(balance));

    let instrument = match scope {
        FlatScope::Tokenized => aaplx_usd_tokenized_instrument(),
        _ => btcusdt_spot_instrument(),
    };

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    match scope {
        FlatScope::NoCachedPosition => {}
        FlatScope::OtherAccount => {
            add_retained_spot_position(
                &cache,
                &instrument,
                AccountId::from("KRAKEN-002"),
                OrderSide::Buy,
            );
        }
        _ => {
            add_retained_spot_position(&cache, &instrument, test_account_id(), OrderSide::Buy);
        }
    }

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();

    assert_no_position_report(&mass_status, instrument.id());
    assert_eq!(
        client.provides_bulk_position_coverage(instrument.id()),
        matches!(
            scope,
            FlatScope::NoCachedPosition | FlatScope::OtherAccount | FlatScope::Tokenized
        ),
        "only the configuration cells leave the instrument uncovered"
    );

    if matches!(scope, FlatScope::WalletReportsDisabled) {
        assert!(mass_status.position_reports().is_empty());
    }
}

/// A zero wallet says nothing about a cached SHORT, which cash mode cannot hold at the venue, so
/// it gets no FLAT.
#[rstest]
#[tokio::test]
async fn test_spot_startup_flat_report_skips_a_cash_short() {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument = btcusdt_spot_instrument();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    add_retained_spot_position(&cache, &instrument, test_account_id(), OrderSide::Sell);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(&[("ZUSD", "1.0")]));

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();

    assert_no_position_report(&mass_status, instrument.id());
    assert!(client.provides_bulk_position_coverage(instrument.id()));
}

/// An incomplete report window does not veto the FLAT.
#[rstest]
#[tokio::test]
async fn test_spot_startup_flat_report_survives_an_incomplete_window() {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument_id = add_retained_btcusdt_long(&cache);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(&[("ZUSD", "1.0")]));
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["DELISTEDPAIR"]));

    let mass_status = connect_and_generate_mass_status(&mut client).await.unwrap();

    assert!(!mass_status.reports_complete());
    assert_flat_report(&mass_status, instrument_id);
}

/// Periodic position checks get no FLAT, since an absent report already means flat for a
/// covered instrument there.
#[rstest]
#[tokio::test]
async fn test_spot_periodic_position_reports_add_no_flat() {
    let (mut client, _rx, cache, state) = wallet_startup_client(|_| {}).await;
    let instrument_id = add_retained_btcusdt_long(&cache);
    *state.spot_balance_json.lock().await = Some(spot_balance_json(&[("ZUSD", "1.0")]));
    client.connect().await.unwrap();

    let reports = client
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

    assert!(
        reports
            .iter()
            .all(|report| report.instrument_id != instrument_id),
        "{reports:?}"
    );
}

const SOLD_OUT_BALANCE: &[(&str, &str)] = &[("ZUSD", "0.0000"), ("USDT", "15003.00000000")];
const SOLD_OUT_LISTED_ZERO_BALANCE: &[(&str, &str)] = &[
    ("ZUSD", "0.0000"),
    ("USDT", "15003.00000000"),
    ("XXBT", "0.0000000000"),
];
const CLOSE_TRADE_IDS: [&str; 2] = ["TCLOSE-AAAAA-000001", "TCLOSE-AAAAA-000002"];

/// A fill of the offline close: `(trade txid, price, vol, cost, fee, time in Unix seconds)`.
type CloseFill = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    u64,
);

fn now_secs() -> u64 {
    get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000_000
}

/// The two fills of the offline close, 0.2 at 30000.0 and 0.3 at 30010.0 with 3.00 USDT fees in
/// all, inside the startup window.
fn offline_close_fills(now: u64) -> [CloseFill; 2] {
    [
        (
            CLOSE_TRADE_IDS[0],
            "30000.0",
            "0.20000000",
            "6000.00000",
            "1.20000",
            now - 300,
        ),
        (
            CLOSE_TRADE_IDS[1],
            "30010.0",
            "0.30000000",
            "9003.00000",
            "1.80000",
            now - 240,
        ),
    ]
}

/// The offline close in `ClosedOrders`: a SELL limit of 0.5 at 30000.0 under `CACHED_SELL_TXID`,
/// filled at an average of 30006.0 for 3.00 USDT in fees.
fn offline_close_order_json(opentm: u64, closetm: u64) -> String {
    json!({
        "error": [],
        "result": {
            "closed": {
                CACHED_SELL_TXID: {
                    "refid": null,
                    "userref": 0,
                    "status": "closed",
                    "reason": null,
                    "opentm": opentm,
                    "closetm": closetm,
                    "starttm": 0,
                    "expiretm": 0,
                    "descr": {
                        "pair": "XBTUSDT",
                        "type": "sell",
                        "ordertype": "limit",
                        "price": "30000.0",
                        "price2": "0",
                        "leverage": "none",
                        "order": "sell 0.50000000 XBTUSDT @ limit 30000.0",
                        "close": ""
                    },
                    "vol": "0.50000000",
                    "vol_exec": "0.50000000",
                    "cost": "15003.00000",
                    "fee": "3.00000",
                    "price": "30006.0",
                    "stopprice": "0.00000",
                    "limitprice": "0.00000",
                    "misc": "",
                    "oflags": "fciq"
                }
            },
            "count": 1
        }
    })
    .to_string()
}

/// One `TradesHistory` page holding `fills` of the offline close.
fn offline_close_trades_json(fills: &[CloseFill]) -> String {
    let trades: serde_json::Map<String, Value> = fills
        .iter()
        .zip(2001..)
        .map(|((txid, price, vol, cost, fee, time), trade_id)| {
            let trade = json!({
                "ordertxid": CACHED_SELL_TXID,
                "postxid": "TKH2SE-M7IF5-CFI7LT",
                "pair": "XBTUSDT",
                "time": time,
                "type": "sell",
                "ordertype": "limit",
                "price": price,
                "cost": cost,
                "fee": fee,
                "vol": vol,
                "margin": "0.00000",
                "misc": "",
                "trade_id": trade_id,
                "maker": true,
                "ledgers": [format!("LCLOSE-AAAAA-{trade_id}")]
            });
            ((*txid).to_string(), trade)
        })
        .collect();

    json!({ "error": [], "result": { "trades": trades, "count": fills.len() } }).to_string()
}

/// Arms one venue snapshot: no open orders, the given closed orders and fills, and `balance`.
/// The mock serves the closed order and fill pages once, so arm again before every later read.
async fn arm_venue_snapshot(
    state: &TestServerState,
    balance: &[(&str, &str)],
    closed_orders: Option<String>,
    trades: Option<String>,
) {
    *state.spot_open_orders_json.lock().await = Some(EMPTY_SPOT_OPEN_ORDERS.to_string());
    *state.closed_orders_json.lock().await = closed_orders;
    *state.trades_history_json.lock().await = trades;
    *state.spot_balance_json.lock().await = Some(spot_balance_json(balance));
}

/// Arms the offline close inside the startup window: the filled SELL, its two fills, and
/// `balance`.
async fn arm_offline_close(state: &TestServerState, balance: &[(&str, &str)]) {
    let now = now_secs();
    arm_venue_snapshot(
        state,
        balance,
        Some(offline_close_order_json(now - 600, now - 240)),
        Some(offline_close_trades_json(&offline_close_fills(now))),
    )
    .await;
}

/// Arms a snapshot with no orders or fills since the position opened, and `balance`.
async fn arm_no_activity(state: &TestServerState, balance: &[(&str, &str)]) {
    arm_venue_snapshot(state, balance, None, None).await;
}

/// The engine of a node trading `instrument`, with the spot cash account cached as a node
/// restores it and Netting registered for the test strategy.
fn spot_harness(instrument: &InstrumentAny) -> ExecutionHarness {
    let harness = ExecutionHarness::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        test_account_id(),
        instrument.clone(),
    );

    let account = AccountAny::from_events(&[test_spot_account_state()]).unwrap();
    harness.cache().borrow_mut().add_account(account).unwrap();
    harness
        .exec_engine()
        .borrow_mut()
        .register_oms_type(test_strategy_id(), OmsType::Netting);
    harness
}

/// Connects an unthrottled wallet-report client over the harness cache and registers it with
/// the harness engine, leaving the harness's event sender in place.
async fn connect_spot_wallet_client(harness: &ExecutionHarness, addr: SocketAddr) {
    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Cash,
        None,
        harness.cache().clone(),
    );

    let config = KrakenExecutionClientConfig {
        use_spot_position_reports: true,
        max_requests_per_second: Some(100_000),
        ..create_test_spot_exec_config(addr)
    };

    let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    harness.register_client(Box::new(client)).unwrap();
}

/// Generates the startup mass status through the registered client, as the node does.
async fn spot_mass_status(
    harness: &ExecutionHarness,
    lookback_mins: Option<u64>,
) -> ExecutionMassStatus {
    try_spot_mass_status(harness, lookback_mins)
        .await
        .unwrap()
        .expect("mass status available")
}

/// Generates the startup mass status through the registered client, as the node does, and returns
/// what the client answers.
#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test only runs mock venue tasks during the await"
)]
async fn try_spot_mass_status(
    harness: &ExecutionHarness,
    lookback_mins: Option<u64>,
) -> anyhow::Result<Option<ExecutionMassStatus>> {
    harness
        .exec_engine()
        .borrow_mut()
        .generate_mass_status(&KRAKEN_CLIENT_ID, lookback_mins)
        .await
}

/// A manager whose clock reads the wall time the mock venue stamps its rows with.
fn spot_manager(harness: &ExecutionHarness, config: ExecutionManagerConfig) -> ExecutionManager {
    let mut clock = VirtualClock::new();
    clock.advance_time(get_atomic_clock_realtime().get_time_ns(), true);
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(clock));
    ExecutionManager::new(clock, harness.cache().clone(), config).unwrap()
}

fn startup_manager_config(
    generate_missing_orders: bool,
    lookback_mins: Option<u64>,
) -> ExecutionManagerConfig {
    ExecutionManagerConfig {
        generate_missing_orders,
        lookback_mins,
        ..Default::default()
    }
}

/// Runs the periodic position check against the registered client.
#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test only runs mock venue tasks during the await"
)]
async fn check_positions_once(
    manager: &mut ExecutionManager,
    harness: &ExecutionHarness,
) -> Vec<OrderEventAny> {
    let engine = harness.exec_engine().borrow();
    let clients = engine.get_all_clients();
    manager.check_positions_consistency(&clients).await
}

/// Caches `O-CLOSE`, a SELL limit of 0.5 at 30000.0 working at the venue as `CACHED_SELL_TXID`
/// and linked to `position_id`.
fn add_cached_closing_order(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    position_id: PositionId,
) -> ClientOrderId {
    let client_order_id = ClientOrderId::from("O-CLOSE");
    let closing = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from_decimal_dp(dec!(0.5), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(30000.0), instrument.price_precision()).unwrap())
        .time_in_force(TimeInForce::Gtc)
        .build();
    let submitted = TestOrderEventStubs::submitted(&closing, test_account_id());
    let accepted = TestOrderEventStubs::accepted(
        &closing,
        test_account_id(),
        VenueOrderId::from(CACHED_SELL_TXID),
    );
    let mut cache = cache.borrow_mut();
    cache
        .add_order(closing, Some(position_id), Some(*KRAKEN_CLIENT_ID), false)
        .unwrap();
    cache.update_order(&submitted).unwrap();
    cache.update_order(&accepted).unwrap();
    client_order_id
}

/// How a restarted node's database holds the position the first node closed.
#[derive(Clone, Copy, Debug)]
enum PersistedPosition {
    Closed,
    OpenBeforeClose,
}

/// Loads `from`'s orders and positions into `to` and rebuilds its indexes, as a restarted node
/// does from its cache database: each order replayed from its events, each position from its
/// fills in time order.
fn restore_execution_state(
    from: &Rc<RefCell<Cache>>,
    to: &Rc<RefCell<Cache>>,
    persisted_position: PersistedPosition,
) {
    let from = from.borrow();
    let mut to = to.borrow_mut();

    for order in from.orders(None, None, None, None, None) {
        let client_order_id = order.client_order_id();
        let events = order.events().into_iter().cloned().collect();
        to.add_order(
            OrderAny::from_events(events).unwrap(),
            from.position_id(&client_order_id).copied(),
            from.client_id(&client_order_id).copied(),
            false,
        )
        .unwrap();
    }

    for position in from.positions(None, None, None, None, None) {
        let instrument = from.instrument(&position.instrument_id).unwrap();
        let mut fills = position.events.clone();
        fills.sort_by_key(|fill| fill.ts_event);
        if matches!(persisted_position, PersistedPosition::OpenBeforeClose) {
            fills.truncate(1);
        }

        let (first, rest) = fills.split_first().unwrap();
        let mut restored = Position::new(instrument, first.clone());
        for fill in rest {
            restored.apply(fill);
        }

        to.add_position(&restored, OmsType::Netting).unwrap();
    }

    to.build_index();
}

fn reconciliation_orders(cache: &Cache, instrument_id: InstrumentId) -> Vec<OrderAny> {
    cache
        .orders(None, Some(&instrument_id), None, None, None)
        .iter()
        .filter(|order| {
            order
                .tags()
                .is_some_and(|tags| tags.contains(&Ustr::from("RECONCILIATION")))
        })
        .map(|order| (**order).clone())
        .collect()
}

/// The offline close recorded once on `position_id`, with the fills' realized PnL and fees.
fn assert_close_recorded_once(
    cache: &Cache,
    instrument: &InstrumentAny,
    position_id: PositionId,
    closing_order_id: ClientOrderId,
) {
    let position = cache.position(&position_id).expect("cached position");
    let mut trade_ids: Vec<String> = position
        .trade_ids()
        .iter()
        .map(ToString::to_string)
        .collect();
    trade_ids.sort();

    assert!(position.is_closed(), "{position:?}");
    assert_eq!(
        position.quantity,
        Quantity::zero(instrument.size_precision())
    );
    assert_eq!(position.strategy_id, test_strategy_id());
    assert_eq!(position.closing_order_id, Some(closing_order_id));
    assert_eq!(position.realized_pnl, Some(Money::from("497.10 USDT")));
    assert_eq!(position.commissions(), vec![Money::from("5.90 USDT")]);
    assert_eq!(position.avg_px_close, Some(dec!(30006.0)));
    assert_eq!(
        trade_ids,
        ["T-OPEN", CLOSE_TRADE_IDS[0], CLOSE_TRADE_IDS[1]]
    );

    let closing_order = cache.order(&closing_order_id).expect("closing order");
    assert_eq!(closing_order.status(), OrderStatus::Filled);
    assert_eq!(closing_order.filled_qty(), Quantity::from("0.50000000"));
    assert_eq!(
        closing_order
            .commissions()
            .values()
            .copied()
            .collect::<Vec<_>>(),
        vec![Money::from("3.00 USDT")]
    );

    assert!(reconciliation_orders(cache, instrument.id()).is_empty());
    let position_ids: Vec<PositionId> = cache
        .positions(None, Some(&instrument.id()), None, None, None)
        .iter()
        .map(|position| position.id)
        .collect();
    assert_eq!(position_ids, vec![position_id]);
    assert!(
        cache
            .positions_open(None, None, None, Some(&test_account_id()), None)
            .is_empty()
    );
}

/// Which order closed the cached LONG at the venue during node downtime.
#[derive(Clone, Copy, Debug)]
enum OfflineClose {
    CachedOrder,
    ClaimedExternalOrder,
}

/// A node whose cache holds the open LONG on `BTC/USDT`, and for `CachedOrder` its working
/// closing order, with the client connected to the mock venue.
struct SpotNode {
    state: TestServerState,
    addr: SocketAddr,
    instrument: InstrumentAny,
    harness: ExecutionHarness,
    position_id: PositionId,
}

/// Starts a node holding the cached LONG whose venue shows the offline close and `balance`.
async fn offline_close_node(close: OfflineClose, balance: &[(&str, &str)]) -> SpotNode {
    let node = spot_node().await;
    if matches!(close, OfflineClose::CachedOrder) {
        add_cached_closing_order(node.harness.cache(), &node.instrument, node.position_id);
    }

    arm_offline_close(&node.state, balance).await;
    connect_spot_wallet_client(&node.harness, node.addr).await;
    node
}

/// Starts a node holding the cached LONG whose venue shows no activity since it opened and
/// `balance`.
async fn no_activity_node(balance: &[(&str, &str)]) -> SpotNode {
    let node = spot_node().await;
    arm_no_activity(&node.state, balance).await;
    connect_spot_wallet_client(&node.harness, node.addr).await;
    node
}

async fn spot_node() -> SpotNode {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let harness = spot_harness(&instrument);
    let position = add_retained_spot_position(
        harness.cache(),
        &instrument,
        test_account_id(),
        OrderSide::Buy,
    );

    SpotNode {
        state,
        addr,
        instrument,
        harness,
        position_id: position.id,
    }
}

/// A startup manager that, when `claimed`, claims the instrument's external orders for the test
/// strategy.
fn claiming_manager(
    harness: &ExecutionHarness,
    claimed: bool,
    generate_missing_orders: bool,
    lookback_mins: Option<u64>,
) -> ExecutionManager {
    let mut manager = spot_manager(
        harness,
        startup_manager_config(generate_missing_orders, lookback_mins),
    );

    if claimed {
        manager
            .claim_external_orders(test_spot_instrument_id(), test_strategy_id())
            .unwrap();
    }

    manager
}

fn venue_closing_order_id(cache: &Cache) -> ClientOrderId {
    *cache
        .client_order_id(&VenueOrderId::from(CACHED_SELL_TXID))
        .expect("closing order cached under its venue order ID")
}

/// Every position and order field reconciliation can change, for before-and-after comparison.
fn ledger_snapshot(cache: &Cache) -> Vec<String> {
    let mut ledger: Vec<String> = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|position| {
            let mut trade_ids: Vec<String> = position
                .trade_ids()
                .iter()
                .map(ToString::to_string)
                .collect();
            trade_ids.sort();
            format!(
                "{} {} {:?} {} {:?} {:?} {:?} {:?} {trade_ids:?}",
                position.id,
                position.strategy_id,
                position.side,
                position.signed_qty,
                position.realized_pnl,
                position.commissions(),
                position.avg_px_close,
                position.closing_order_id,
            )
        })
        .chain(
            cache
                .orders(None, None, None, None, None)
                .iter()
                .map(|order| {
                    format!(
                        "{} {} {:?} {} {:?} {:?}",
                        order.client_order_id(),
                        order.strategy_id(),
                        order.status(),
                        order.filled_qty(),
                        order.avg_px(),
                        order.commissions(),
                    )
                }),
        )
        .collect();

    ledger.sort();
    ledger
}

fn signed_open_qty(cache: &Cache, instrument_id: InstrumentId) -> Decimal {
    cache
        .positions_open(
            None,
            Some(&instrument_id),
            None,
            Some(&test_account_id()),
            None,
        )
        .iter()
        .map(|position| position.signed_qty)
        .sum()
}

fn summed_realized_pnl(cache: &Cache, instrument_id: InstrumentId) -> Decimal {
    cache
        .positions(None, Some(&instrument_id), None, None, None)
        .iter()
        .filter_map(|position| position.realized_pnl)
        .map(|pnl| pnl.as_decimal())
        .sum()
}

fn summed_commissions(cache: &Cache, instrument_id: InstrumentId) -> Decimal {
    cache
        .positions(None, Some(&instrument_id), None, None, None)
        .iter()
        .flat_map(|position| position.commissions())
        .map(|commission| commission.as_decimal())
        .sum()
}

/// A cached LONG whose cached closing order filled during node downtime closes with the
/// fills' realized PnL and fees, under a bounded or an unbounded startup window.
#[rstest]
#[case::bounded_absent_row(SOLD_OUT_BALANCE, Some(60))]
#[case::bounded_listed_zero(SOLD_OUT_LISTED_ZERO_BALANCE, Some(60))]
#[case::unbounded(SOLD_OUT_BALANCE, None)]
#[tokio::test]
async fn test_spot_startup_closes_cached_position_from_cached_closing_order(
    #[case] balance: &[(&str, &str)],
    #[case] lookback_mins: Option<u64>,
) {
    let node = offline_close_node(OfflineClose::CachedOrder, balance).await;
    let mut manager = claiming_manager(&node.harness, false, true, lookback_mins);

    let mass_status = spot_mass_status(&node.harness, lookback_mins).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert_eq!(
        mass_status.lookback_start().is_some(),
        lookback_mins.is_some()
    );
    assert!(mass_status.reports_complete());
    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    assert!(result.external_orders.is_empty());
    assert_close_recorded_once(
        &node.harness.cache().borrow(),
        &node.instrument,
        node.position_id,
        ClientOrderId::from("O-CLOSE"),
    );
}

/// A cached LONG closed offline by an order placed outside the node closes with the fills'
/// realized PnL and fees when the strategy claims the instrument's external orders, under a
/// bounded or an unbounded startup window.
#[rstest]
#[case::bounded(Some(60))]
#[case::unbounded(None)]
#[tokio::test]
async fn test_spot_startup_closes_cached_position_from_claimed_external_order(
    #[case] lookback_mins: Option<u64>,
) {
    let node = offline_close_node(OfflineClose::ClaimedExternalOrder, SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, true, true, lookback_mins);

    let mass_status = spot_mass_status(&node.harness, lookback_mins).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert_eq!(
        mass_status.lookback_start().is_some(),
        lookback_mins.is_some()
    );
    assert!(mass_status.reports_complete());
    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    assert_eq!(result.external_orders.len(), 1);
    let cache = node.harness.cache().borrow();
    let closing_order_id = venue_closing_order_id(&cache);
    let closing_order = cache.order(&closing_order_id).unwrap();
    assert_eq!(closing_order.strategy_id(), test_strategy_id());
    assert_eq!(closing_order.tags(), None);
    drop(closing_order);
    assert_close_recorded_once(&cache, &node.instrument, node.position_id, closing_order_id);
}

/// What the startup reconciled before the periodic position check runs.
#[derive(Clone, Copy, Debug)]
enum ReconciledAtStartup {
    OfflineClose(OfflineClose),
    Withdrawal { claimed: bool },
}

/// The periodic position check after startup reconciled an offline close or a withdrawal
/// records nothing: no events, and the positions and orders stay as startup left them.
#[rstest]
#[case::cached_order(ReconciledAtStartup::OfflineClose(OfflineClose::CachedOrder))]
#[case::claimed_external_order(ReconciledAtStartup::OfflineClose(
    OfflineClose::ClaimedExternalOrder
))]
#[case::claimed_withdrawal(ReconciledAtStartup::Withdrawal { claimed: true })]
#[case::unclaimed_withdrawal(ReconciledAtStartup::Withdrawal { claimed: false })]
#[tokio::test]
async fn test_spot_periodic_position_check_after_startup_records_nothing(
    #[case] reconciled: ReconciledAtStartup,
) {
    let (node, claimed) = match reconciled {
        ReconciledAtStartup::OfflineClose(close) => (
            offline_close_node(close, SOLD_OUT_BALANCE).await,
            matches!(close, OfflineClose::ClaimedExternalOrder),
        ),
        ReconciledAtStartup::Withdrawal { claimed } => {
            (no_activity_node(SOLD_OUT_BALANCE).await, claimed)
        }
    };

    let mut manager = claiming_manager(&node.harness, claimed, true, Some(60));
    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let startup = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());
    assert_flat_report(&mass_status, node.instrument.id());
    assert!(startup.unresolved_positions.is_empty());
    let ledger = ledger_snapshot(&node.harness.cache().borrow());
    let reconciliation_order_count =
        reconciliation_orders(&node.harness.cache().borrow(), node.instrument.id()).len();

    arm_no_activity(&node.state, SOLD_OUT_BALANCE).await;
    let events = check_positions_once(&mut manager, &node.harness).await;

    assert!(events.is_empty(), "{events:?}");
    let cache = node.harness.cache().borrow();
    assert_eq!(ledger_snapshot(&cache), ledger);
    assert_eq!(
        reconciliation_orders(&cache, node.instrument.id()).len(),
        reconciliation_order_count
    );
}

/// A node restarted from the persisted state of a reconciled offline close reconciles the same
/// venue state without recording the close again.
#[rstest]
#[case::cached_order(OfflineClose::CachedOrder)]
#[case::claimed_external_order(OfflineClose::ClaimedExternalOrder)]
#[tokio::test]
async fn test_spot_restart_after_reconciled_offline_close_records_it_once(
    #[case] close: OfflineClose,
) {
    let claimed = matches!(close, OfflineClose::ClaimedExternalOrder);
    let node = offline_close_node(close, SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, claimed, true, Some(60));
    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let startup = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());
    assert!(startup.unresolved_positions.is_empty());
    let closing_order_id = venue_closing_order_id(&node.harness.cache().borrow());
    assert_close_recorded_once(
        &node.harness.cache().borrow(),
        &node.instrument,
        node.position_id,
        closing_order_id,
    );

    let restarted = spot_harness(&node.instrument);
    restore_execution_state(
        node.harness.cache(),
        restarted.cache(),
        PersistedPosition::Closed,
    );
    arm_offline_close(&node.state, SOLD_OUT_BALANCE).await;
    connect_spot_wallet_client(&restarted, node.addr).await;
    let mut restarted_manager = claiming_manager(&restarted, claimed, true, Some(60));
    let restart_status = spot_mass_status(&restarted, Some(60)).await;
    let restart =
        restarted_manager.reconcile_execution_mass_status(&restart_status, restarted.exec_engine());

    let venue_order_id = VenueOrderId::from(CACHED_SELL_TXID);
    assert_eq!(
        restart_status.order_reports()[&venue_order_id].order_status,
        OrderStatus::Filled
    );
    let mut restart_trade_ids: Vec<String> = restart_status.fill_reports()[&venue_order_id]
        .iter()
        .map(|fill| fill.trade_id.to_string())
        .collect();
    restart_trade_ids.sort();
    assert_eq!(restart_trade_ids, CLOSE_TRADE_IDS);
    assert_no_position_report(&restart_status, node.instrument.id());
    assert!(restart.events.is_empty(), "{:?}", restart.events);
    assert!(restart.external_orders.is_empty());
    assert!(restart.unresolved_positions.is_empty());
    assert_close_recorded_once(
        &restarted.cache().borrow(),
        &node.instrument,
        node.position_id,
        closing_order_id,
    );
}

/// A cached LONG whose asset left the wallet without a trade closes at its cached entry when the
/// strategy claims the instrument, with no closing fee, so the opening fee is the only realized
/// PnL. The reconciliation flag does not tell this adjustment from recovered fills, which carry
/// it too; the zero closing PnL and the single commission do.
#[rstest]
#[case::bounded(Some(60))]
#[case::unbounded(None)]
#[tokio::test]
async fn test_spot_startup_withdrawal_closes_claimed_position_at_entry_without_closing_pnl(
    #[case] lookback_mins: Option<u64>,
) {
    let node = no_activity_node(SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, true, true, lookback_mins);

    let mass_status = spot_mass_status(&node.harness, lookback_mins).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    let cache = node.harness.cache().borrow();
    let position = cache.position(&node.position_id).unwrap();
    assert!(position.is_closed());
    assert_eq!(position.strategy_id, test_strategy_id());
    assert_eq!(position.avg_px_close, Some(dec!(29000.0)));
    assert_eq!(position.realized_pnl, Some(Money::from("-2.90 USDT")));
    assert_eq!(position.commissions(), vec![Money::from("2.90 USDT")]);
    let trade_ids = position.trade_ids();
    assert_eq!(trade_ids.len(), 2);
    assert!(trade_ids.contains(&TradeId::from("T-OPEN")));
    assert!(
        trade_ids
            .iter()
            .all(|trade_id| !CLOSE_TRADE_IDS.contains(&trade_id.as_str())),
        "{trade_ids:?}"
    );

    let closing_order = cache.order(&position.closing_order_id.unwrap()).unwrap();
    assert_eq!(
        closing_order.tags(),
        Some([Ustr::from("RECONCILIATION")].as_slice())
    );
    assert_eq!(closing_order.order_type(), OrderType::Market);
    assert!(closing_order.commissions().is_empty());
    assert!(closing_order.init_event().reconciliation);

    let OrderEventAny::Filled(fill) = closing_order.last_event() else {
        panic!("closing order last event: {:?}", closing_order.last_event());
    };

    assert_eq!(fill.commission, None);
    assert_eq!(fill.last_px, Price::from("29000.0"));
    assert!(fill.reconciliation);
}

/// Without a claim, the withdrawal adjustment nets the instrument flat at the cached entry with
/// no closing fee. Which position takes the offsetting fill is the engine's attribution and is
/// not pinned here.
#[rstest]
#[case::bounded(Some(60))]
#[case::unbounded(None)]
#[tokio::test]
async fn test_spot_startup_withdrawal_nets_unclaimed_position_flat_at_entry(
    #[case] lookback_mins: Option<u64>,
) {
    let node = no_activity_node(SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, false, true, lookback_mins);

    let mass_status = spot_mass_status(&node.harness, lookback_mins).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    let cache = node.harness.cache().borrow();
    let instrument_id = node.instrument.id();
    assert_eq!(signed_open_qty(&cache, instrument_id), Decimal::ZERO);
    let adjustments = reconciliation_orders(&cache, instrument_id);
    assert!(!adjustments.is_empty());

    for order in &adjustments {
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.avg_px(), Some(dec!(29000.0)));
        assert!(order.commissions().is_empty());
    }

    assert_eq!(summed_realized_pnl(&cache, instrument_id), dec!(-2.90));
    assert_eq!(summed_commissions(&cache, instrument_id), dec!(2.90));
}

/// With `generate_missing_orders` disabled, a cached LONG whose asset left the wallet is reported
/// unresolved, which stops node startup, and the cache is left as it was.
#[rstest]
#[case::bounded(Some(60))]
#[case::unbounded(None)]
#[tokio::test]
async fn test_spot_startup_withdrawal_is_unresolved_when_missing_orders_are_disabled(
    #[case] lookback_mins: Option<u64>,
) {
    let node = no_activity_node(SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, false, false, lookback_mins);
    let ledger = ledger_snapshot(&node.harness.cache().borrow());

    let mass_status = spot_mass_status(&node.harness, lookback_mins).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert_flat_report(&mass_status, node.instrument.id());
    let flat = &mass_status.position_reports()[&node.instrument.id()][0];
    assert_eq!(
        result.unresolved_positions,
        vec![format!(
            "account={}, instrument={}, venue_position_id=None, venue_quantity={}: generate_missing_orders is disabled",
            flat.account_id, flat.instrument_id, flat.signed_decimal_qty,
        )]
    );
    assert!(result.events.is_empty(), "{:?}", result.events);
    assert!(result.external_orders.is_empty());
    let cache = node.harness.cache().borrow();
    assert_eq!(ledger_snapshot(&cache), ledger);
    let position = cache.position(&node.position_id).unwrap();
    assert_eq!(position.signed_qty, dec!(0.5));
    assert_eq!(position.realized_pnl, Some(Money::from("-2.90 USDT")));
}

/// An offline close by an unclaimed external order inside the window nets the instrument flat
/// with each venue fill applied once and no adjustment order. Which position takes the fills is
/// the engine's attribution and is not pinned here.
#[rstest]
#[tokio::test]
async fn test_spot_startup_unclaimed_offline_close_nets_the_instrument_flat() {
    let node = offline_close_node(OfflineClose::ClaimedExternalOrder, SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, false, true, Some(60));

    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    let cache = node.harness.cache().borrow();
    let instrument_id = node.instrument.id();
    assert_eq!(signed_open_qty(&cache, instrument_id), Decimal::ZERO);
    let applied: Vec<TradeId> = cache
        .positions(None, Some(&instrument_id), None, None, None)
        .iter()
        .flat_map(|position| position.trade_ids())
        .collect();

    for trade_id in CLOSE_TRADE_IDS {
        assert_eq!(
            applied
                .iter()
                .filter(|applied| applied.as_str() == trade_id)
                .count(),
            1,
            "{trade_id} in {applied:?}"
        );
    }

    assert!(reconciliation_orders(&cache, instrument_id).is_empty());
}

/// A restart whose database holds the filled closing order but the position as it stood before
/// the close gets a FLAT for the stale LONG. The order's fills are not applied again, so the
/// engine offsets the LONG at its entry with no fee, or with `generate_missing_orders` disabled
/// reports it unresolved and leaves the cache as restored.
#[rstest]
#[case::missing_orders_generated(true)]
#[case::missing_orders_disabled(false)]
#[tokio::test]
async fn test_spot_restart_with_close_persisted_on_the_order_only_reports_the_stale_long(
    #[case] generate_missing_orders: bool,
) {
    let node = offline_close_node(OfflineClose::CachedOrder, SOLD_OUT_BALANCE).await;
    let mut manager = claiming_manager(&node.harness, false, true, Some(60));
    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let startup = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());
    assert!(startup.unresolved_positions.is_empty());

    let restarted = spot_harness(&node.instrument);
    restore_execution_state(
        node.harness.cache(),
        restarted.cache(),
        PersistedPosition::OpenBeforeClose,
    );
    let restored = ledger_snapshot(&restarted.cache().borrow());
    arm_offline_close(&node.state, SOLD_OUT_BALANCE).await;
    connect_spot_wallet_client(&restarted, node.addr).await;
    let mut restarted_manager =
        claiming_manager(&restarted, false, generate_missing_orders, Some(60));
    let restart_status = spot_mass_status(&restarted, Some(60)).await;
    let restart =
        restarted_manager.reconcile_execution_mass_status(&restart_status, restarted.exec_engine());

    assert_flat_report(&restart_status, node.instrument.id());
    let cache = restarted.cache().borrow();
    let position = cache.position(&node.position_id).unwrap();
    assert_eq!(position.signed_qty, dec!(0.5));
    assert_eq!(position.realized_pnl, Some(Money::from("-2.90 USDT")));
    assert_eq!(position.trade_ids(), vec![TradeId::from("T-OPEN")]);
    drop(position);
    let closing_order = cache.order(&ClientOrderId::from("O-CLOSE")).unwrap();
    assert_eq!(closing_order.status(), OrderStatus::Filled);
    assert_eq!(
        closing_order
            .commissions()
            .values()
            .copied()
            .collect::<Vec<_>>(),
        vec![Money::from("3.00 USDT")]
    );
    drop(closing_order);

    if generate_missing_orders {
        assert!(
            restart.unresolved_positions.is_empty(),
            "{:?}",
            restart.unresolved_positions
        );
        assert_eq!(signed_open_qty(&cache, node.instrument.id()), Decimal::ZERO);
        let adjustments = reconciliation_orders(&cache, node.instrument.id());
        assert_eq!(adjustments.len(), 1);
        assert_eq!(adjustments[0].status(), OrderStatus::Filled);
        assert_eq!(adjustments[0].avg_px(), Some(dec!(29000.0)));
        assert!(adjustments[0].commissions().is_empty());
    } else {
        let flat = &restart_status.position_reports()[&node.instrument.id()][0];
        assert_eq!(
            restart.unresolved_positions,
            vec![format!(
                "account={}, instrument={}, venue_position_id=None, venue_quantity={}: generate_missing_orders is disabled",
                flat.account_id, flat.instrument_id, flat.signed_decimal_qty,
            )]
        );
        assert!(restart.events.is_empty(), "{:?}", restart.events);
        assert_eq!(ledger_snapshot(&cache), restored);
    }
}

/// The closed position, its realized PnL and fees, after the engine inferred the part of the
/// close the fill reports did not carry.
struct InferredClose {
    realized_pnl: &'static str,
    commissions: &'static str,
    closing_order_commissions: &'static [&'static str],
    venue_trade_ids: &'static [&'static str],
    inferred_qty: &'static str,
    inferred_px: &'static str,
}

/// The cached LONG closed by `O-CLOSE`, with the venue fills applied once and the remainder of
/// the order filled by one inferred fill without a commission.
fn assert_close_with_inferred_fill(
    cache: &Cache,
    instrument: &InstrumentAny,
    position_id: PositionId,
    expected: &InferredClose,
) {
    let position = cache.position(&position_id).expect("cached position");
    assert!(position.is_closed(), "{position:?}");
    assert_eq!(
        position.quantity,
        Quantity::zero(instrument.size_precision())
    );
    assert_eq!(
        position.closing_order_id,
        Some(ClientOrderId::from("O-CLOSE"))
    );
    assert_eq!(position.avg_px_close, Some(dec!(30006.0)));
    assert_eq!(
        position.realized_pnl,
        Some(Money::from(expected.realized_pnl))
    );
    assert_eq!(
        position.commissions(),
        vec![Money::from(expected.commissions)]
    );
    drop(position);

    let closing_order = cache.order(&ClientOrderId::from("O-CLOSE")).unwrap();
    assert_eq!(closing_order.status(), OrderStatus::Filled);
    assert_eq!(closing_order.filled_qty(), Quantity::from("0.50000000"));
    assert_eq!(
        closing_order
            .commissions()
            .values()
            .copied()
            .collect::<Vec<_>>(),
        expected
            .closing_order_commissions
            .iter()
            .map(|commission| Money::from(*commission))
            .collect::<Vec<_>>()
    );

    let (venue_fills, inferred_fills): (Vec<OrderFilled>, Vec<OrderFilled>) = closing_order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill.clone()),
            _ => None,
        })
        .partition(|fill| CLOSE_TRADE_IDS.contains(&fill.trade_id.as_str()));

    let mut venue_trade_ids: Vec<String> = venue_fills
        .iter()
        .map(|fill| fill.trade_id.to_string())
        .collect();
    venue_trade_ids.sort();
    assert_eq!(venue_trade_ids, expected.venue_trade_ids);
    assert_eq!(inferred_fills.len(), 1, "{inferred_fills:?}");
    assert_eq!(
        inferred_fills[0].last_qty,
        Quantity::from(expected.inferred_qty)
    );
    assert_eq!(inferred_fills[0].last_px, Price::from(expected.inferred_px));
    assert_eq!(inferred_fills[0].commission, None);
    assert!(reconciliation_orders(cache, instrument.id()).is_empty());
}

/// When the closing order's fill rows cannot all be parsed, the FLAT still goes out and the
/// engine fills the remainder of the reported FILLED order with an inferred fill at the price
/// that keeps the order's average, without a commission.
#[rstest]
#[case::one_row_unparsable(
    false,
    InferredClose {
        realized_pnl: "498.90 USDT",
        commissions: "4.10 USDT",
        closing_order_commissions: &["1.20 USDT"],
        venue_trade_ids: &[CLOSE_TRADE_IDS[0]],
        inferred_qty: "0.30000000",
        inferred_px: "30010.0",
    }
)]
#[case::all_rows_unparsable(
    true,
    InferredClose {
        realized_pnl: "500.10 USDT",
        commissions: "2.90 USDT",
        closing_order_commissions: &[],
        venue_trade_ids: &[],
        inferred_qty: "0.50000000",
        inferred_px: "30006.0",
    }
)]
#[tokio::test]
async fn test_spot_startup_closes_cached_position_with_incomplete_closing_fills(
    #[case] all_rows_unparsable: bool,
    #[case] expected: InferredClose,
) {
    let node = spot_node().await;
    add_cached_closing_order(node.harness.cache(), &node.instrument, node.position_id);
    let now = now_secs();
    let mut fills = offline_close_fills(now);
    fills[1].2 = "not_a_number";
    if all_rows_unparsable {
        fills[0].2 = "not_a_number";
    }

    arm_venue_snapshot(
        &node.state,
        SOLD_OUT_BALANCE,
        Some(offline_close_order_json(now - 600, now - 240)),
        Some(offline_close_trades_json(&fills)),
    )
    .await;
    connect_spot_wallet_client(&node.harness, node.addr).await;
    let mut manager = claiming_manager(&node.harness, false, true, Some(60));

    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert!(!mass_status.reports_complete());
    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    assert_close_with_inferred_fill(
        &node.harness.cache().borrow(),
        &node.instrument,
        node.position_id,
        &expected,
    );
}

/// A closing order whose first fill predates the lookback cutoff closes the cached LONG with the
/// in-window fill and its fee, and an inferred fill without a commission for the part before the
/// cutoff.
#[rstest]
#[tokio::test]
async fn test_spot_startup_closes_cached_position_with_a_fill_before_the_lookback() {
    let node = spot_node().await;
    add_cached_closing_order(node.harness.cache(), &node.instrument, node.position_id);
    let now = now_secs();
    let in_window_fills = &offline_close_fills(now)[1..];
    arm_venue_snapshot(
        &node.state,
        SOLD_OUT_BALANCE,
        Some(offline_close_order_json(now - 4000, now - 240)),
        Some(offline_close_trades_json(in_window_fills)),
    )
    .await;
    connect_spot_wallet_client(&node.harness, node.addr).await;
    let mut manager = claiming_manager(&node.harness, false, true, Some(60));

    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());

    assert!(mass_status.reports_complete());
    assert_flat_report(&mass_status, node.instrument.id());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
    assert_close_with_inferred_fill(
        &node.harness.cache().borrow(),
        &node.instrument,
        node.position_id,
        &InferredClose {
            realized_pnl: "498.30 USDT",
            commissions: "4.70 USDT",
            closing_order_commissions: &["1.80 USDT"],
            venue_trade_ids: &[CLOSE_TRADE_IDS[1]],
            inferred_qty: "0.20000000",
            inferred_px: "30000.0",
        },
    );
}

const RESTORED_CLIENT_ORDER_ID: &str = "O-RESTORED";
const RESTORED_VENUE_ORDER_ID: &str = "ORESTO-AAAAA-AAAAAA";

/// The `exec_id` of Kraken's documented `trade` frame.
const RESTORED_TRADE_ID: &str = "TGBB7L-HT5LX-J3BZ4A";

/// How a restarted node's cache holds the SELL that Kraken rests as `RESTORED_VENUE_ORDER_ID`.
#[derive(Clone, Copy, Debug)]
enum CachedSpotOrder {
    /// Submitted by this client and accepted.
    Accepted,
    /// Submitted by this client and not yet accepted, so without a venue order ID.
    InFlight,
    /// As `Accepted`, for a quote quantity.
    QuoteQuantity,
    /// As `InFlight`, for a quote quantity.
    QuoteQuantityInFlight,
    /// As `Accepted`, routed to another execution client.
    OtherClient,
    /// As `Accepted`, on another account.
    OtherAccount,
    /// As `Accepted`, owned by the `EXTERNAL` strategy.
    External,
    /// Built by reconciliation: never submitted, and accepted by a reconciliation event only.
    Reconciled,
    /// As `Accepted`, then canceled.
    Closed,
}

/// Caches `client_order_id`, a SELL limit of 1.0 at 26599.9 on `instrument` that Kraken holds as
/// `RESTORED_VENUE_ORDER_ID`, in the state `kind` names.
fn add_cached_spot_order(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    kind: CachedSpotOrder,
    client_order_id: ClientOrderId,
) -> OrderAny {
    let strategy_id = match kind {
        CachedSpotOrder::External => StrategyId::from("EXTERNAL"),
        _ => test_strategy_id(),
    };

    let client_id = match kind {
        CachedSpotOrder::OtherClient => ClientId::from("KRAKEN-OTHER"),
        _ => *KRAKEN_CLIENT_ID,
    };

    let account_id = match kind {
        CachedSpotOrder::OtherAccount => AccountId::from("KRAKEN-002"),
        _ => test_account_id(),
    };

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from_decimal_dp(dec!(1.0), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(26599.9), instrument.price_precision()).unwrap())
        .time_in_force(TimeInForce::Gtc)
        .quote_quantity(matches!(
            kind,
            CachedSpotOrder::QuoteQuantity | CachedSpotOrder::QuoteQuantityInFlight
        ))
        .build();
    let venue_order_id = VenueOrderId::from(RESTORED_VENUE_ORDER_ID);

    let OrderEventAny::Accepted(mut accepted) =
        TestOrderEventStubs::accepted(&order, account_id, venue_order_id)
    else {
        panic!("expected an acceptance stub");
    };

    accepted.reconciliation = matches!(kind, CachedSpotOrder::Reconciled);

    let mut events = Vec::new();
    if !matches!(kind, CachedSpotOrder::Reconciled) {
        events.push(TestOrderEventStubs::submitted(&order, account_id));
    }

    if !matches!(
        kind,
        CachedSpotOrder::InFlight | CachedSpotOrder::QuoteQuantityInFlight
    ) {
        events.push(OrderEventAny::Accepted(accepted));
    }

    if matches!(kind, CachedSpotOrder::Closed) {
        events.push(TestOrderEventStubs::canceled(
            &order,
            account_id,
            Some(venue_order_id),
        ));
    }

    let mut cache = cache.borrow_mut();
    cache
        .add_order(order.clone(), None, Some(client_id), false)
        .unwrap();

    for event in &events {
        cache.update_order(event).unwrap();
    }

    order
}

/// Connects a spot client over the harness cache, as a restarted node does, and registers it with
/// the harness engine.
async fn connect_restarted_spot_client(
    harness: &ExecutionHarness,
    addr: SocketAddr,
    use_ws_trade: bool,
) {
    let core = ExecutionClientCore::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        *KRAKEN_VENUE,
        OmsType::Netting,
        test_account_id(),
        AccountType::Cash,
        None,
        harness.cache().clone(),
    );

    let config = KrakenExecutionClientConfig {
        use_ws_trade,
        ..create_test_spot_exec_config(addr)
    };

    let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    harness.register_client(Box::new(client)).unwrap();
}

/// Generates the client's startup mass status without reconciling it, as a node reads the venue
/// before it starts trading, which ends the client's startup read.
async fn end_startup_read(harness: &ExecutionHarness) {
    spot_mass_status(harness, Some(60)).await;
}

/// Kraken's documented `trade` frame as a 0.4 fill of `RESTORED_VENUE_ORDER_ID` on `instrument`.
/// Like the documented frame, it carries no `order_qty`, and it carries `cl_ord_id` only when
/// given one.
fn restored_order_trade_frame(instrument: &InstrumentAny, cl_ord_id: Option<&str>) -> String {
    let mut frame: Value =
        serde_json::from_str(&load_test_data("ws_executions_trade_doc_example.json")).unwrap();
    let exec = &mut frame["data"][0];
    exec["order_id"] = json!(RESTORED_VENUE_ORDER_ID);
    exec["symbol"] = json!(instrument.id().symbol.as_str());
    exec["last_qty"] = json!(0.4);
    exec["cum_qty"] = json!(0.4);
    exec["cost"] = json!(10639.96);
    exec["cum_cost"] = json!(10639.96);
    exec["fees"][0]["asset"] = json!("USDT");
    assert_eq!(exec["exec_id"], json!(RESTORED_TRADE_ID));
    assert!(exec.get("order_qty").is_none() && exec.get("cl_ord_id").is_none());

    if let Some(cl_ord_id) = cl_ord_id {
        exec["cl_ord_id"] = json!(cl_ord_id);
    }

    frame.to_string()
}

/// Sends `frame` and routes the client's events until the order's fill lands, then briefly longer
/// so that any later event lands too.
async fn fill_restored_order(
    harness: &mut ExecutionHarness,
    state: &TestServerState,
    frame: String,
    client_order_id: ClientOrderId,
) {
    state.ws_message_tx.send(frame).unwrap();

    let filled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    assert!(filled, "no fill applied: {:?}", harness.routed());
    harness.pump_for(Duration::from_millis(300)).await;
}

/// The trade ID of each fill `order` took, and whether it applied through reconciliation, as a
/// fill report applies.
fn applied_fills(order: &OrderAny) -> Vec<(TradeId, bool)> {
    order
        .events()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.trade_id, fill.reconciliation)),
            _ => None,
        })
        .collect()
}

/// An order's status, quantities and the trade ID of each fill it took, in order.
#[derive(Debug, PartialEq)]
struct FillState {
    status: OrderStatus,
    quantity: Decimal,
    filled: Decimal,
    leaves: Decimal,
    trade_ids: Vec<TradeId>,
}

impl FillState {
    fn new(status: OrderStatus, quantity: Decimal, filled: Decimal, trade_ids: &[&str]) -> Self {
        Self {
            status,
            quantity,
            filled,
            leaves: quantity - filled,
            trade_ids: trade_ids.iter().map(|id| TradeId::from(*id)).collect(),
        }
    }
}

fn fill_state(cache: &Cache, client_order_id: &ClientOrderId) -> FillState {
    let order = cache.order(client_order_id).expect("cached order");

    FillState {
        status: order.status(),
        quantity: order.quantity().as_decimal(),
        filled: order.filled_qty().as_decimal(),
        leaves: order.leaves_qty().as_decimal(),
        trade_ids: order.trade_ids().into_iter().copied().collect(),
    }
}

/// An order the client submitted before a restart keeps its quantity when the stream reports its
/// next fill without `order_qty`, and the fill applies once with the venue trade ID, whether the
/// frame names the order by its venue order ID alone or also echoes its shortened `cl_ord_id`.
#[rstest]
#[case::venue_order_id_only(RESTORED_CLIENT_ORDER_ID, false)]
#[case::echoed_shortened_cl_ord_id("O-20260515-120000-001-001-1", true)]
#[tokio::test]
async fn test_spot_restored_order_trade_frame_applies_as_its_fill(
    #[case] client_order_id: &str,
    #[case] echo_cl_ord_id: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(client_order_id);
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;
    end_startup_read(&harness).await;
    let frame = restored_order_trade_frame(&instrument, echo_cl_ord_id.then_some(&*cl_ord_id));

    fill_restored_order(&mut harness, &state, frame, client_order_id).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_order_status(&cache, &client_order_id, OrderStatus::PartiallyFilled);
    assert_eq!(cached.quantity().as_decimal(), dec!(1.0));
    assert_filled_qty(&cache, &client_order_id, dec!(0.4));
    assert_eq!(cached.trade_ids(), vec![&TradeId::from(RESTORED_TRADE_ID)]);
    assert!(
        !cached
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Updated(_))),
        "{:?}",
        cached.events(),
    );
    assert_tracked_used_events(harness.routed());
}

/// An order pending cancel at the restart stays pending cancel through its next fill, which
/// applies once: as a fill report during the client's startup read, and as an order event after it.
#[rstest]
#[case::during_startup_read(true)]
#[case::after_startup_read(false)]
#[tokio::test]
async fn test_spot_restored_pending_cancel_order_trade_frame_keeps_pending_cancel(
    #[case] during_startup_read: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = order.client_order_id();
    harness.mark_pending_cancel(&order, None);
    connect_restarted_spot_client(&harness, addr, false).await;
    if !during_startup_read {
        end_startup_read(&harness).await;
    }

    let frame = restored_order_trade_frame(&instrument, None);

    fill_restored_order(&mut harness, &state, frame, client_order_id).await;

    let cache = harness.cache().borrow();
    assert_order_status(&cache, &client_order_id, OrderStatus::PendingCancel);
    assert_filled_qty(&cache, &client_order_id, dec!(0.4));
    assert_eq!(
        applied_fills(&cache.order(&client_order_id).unwrap()),
        [(TradeId::from(RESTORED_TRADE_ID), during_startup_read)],
    );

    if !during_startup_read {
        assert_tracked_used_events(harness.routed());
    }
}

/// A fill of a restored order as the client sent it to the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SentFill {
    /// An `OrderFilled` order event.
    Event(TradeId),
    /// A fill report.
    Report(TradeId),
}

/// A receiver waiting for the client to send an event its predicate accepts.
type TapWaiter = (
    Box<dyn Fn(&ExecutionEvent) -> bool + Send>,
    tokio::sync::oneshot::Sender<()>,
);

/// The events a client sends on their way to the harness engine: the fills among them, in order,
/// and the waiters still to fire.
#[derive(Clone, Default)]
struct EventTap {
    fills: Arc<std::sync::Mutex<Vec<SentFill>>>,
    waiters: Arc<std::sync::Mutex<Vec<TapWaiter>>>,
}

impl EventTap {
    /// Returns a receiver that fires once the client has sent an event `accepts` matches, after
    /// that event and every one before it reached the engine's channel.
    fn once(
        &self,
        accepts: impl Fn(&ExecutionEvent) -> bool + Send + 'static,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.waiters.lock().unwrap().push((Box::new(accepts), tx));
        rx
    }

    /// Returns a receiver that fires once the client has sent a fill.
    fn once_filled(&self) -> tokio::sync::oneshot::Receiver<()> {
        self.once(|event| sent_fill(event).is_some())
    }

    /// The fills the client has sent, in order.
    fn fills(&self) -> Vec<SentFill> {
        self.fills.lock().unwrap().clone()
    }
}

fn sent_fill(event: &ExecutionEvent) -> Option<SentFill> {
    match event {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(SentFill::Event(fill.trade_id)),
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            Some(SentFill::Report(fill.trade_id))
        }
        _ => None,
    }
}

/// Runs `connect`, which connects a client and registers it with the harness engine, with the
/// client's events passing through a tap on their way to that engine.
async fn connect_tapped(connect: impl Future<Output = ()>) -> EventTap {
    let engine_sender = get_exec_event_sender();
    let (tap_tx, mut tap_rx) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
    let tap = EventTap::default();
    let observed = tap.clone();
    let forward = engine_sender.clone();

    tokio::spawn(async move {
        while let Some(event) = tap_rx.recv().await {
            let fill = sent_fill(&event);

            let fired: Vec<TapWaiter> = {
                let mut waiters = observed.waiters.lock().unwrap();
                let (fired, pending) = waiters.drain(..).partition(|(accepts, _)| accepts(&event));
                *waiters = pending;
                fired
            };

            let _ = forward.send(event);

            if let Some(fill) = fill {
                observed.fills.lock().unwrap().push(fill);
            }

            for (_, released) in fired {
                let _ = released.send(());
            }
        }
    });

    replace_exec_event_sender(tap_tx);
    connect.await;
    replace_exec_event_sender(engine_sender);
    tap
}

/// Connects a wallet-report client as `connect_spot_wallet_client` does, with its events passing
/// through a tap on their way to the harness engine.
async fn connect_tapped_spot_wallet_client(
    harness: &ExecutionHarness,
    addr: SocketAddr,
) -> EventTap {
    connect_tapped(connect_spot_wallet_client(harness, addr)).await
}

/// Kraken's documented `trade` frame as the first fill of the offline close, `CLOSE_TRADE_IDS[0]`
/// for 0.2 of `CACHED_SELL_TXID` at 30000.0, made at `time` in Unix seconds.
fn closing_trade_frame(instrument: &InstrumentAny, time: u64) -> String {
    let mut frame: Value =
        serde_json::from_str(&load_test_data("ws_executions_trade_doc_example.json")).unwrap();
    let exec = &mut frame["data"][0];
    exec["order_id"] = json!(CACHED_SELL_TXID);
    exec["exec_id"] = json!(CLOSE_TRADE_IDS[0]);
    exec["symbol"] = json!(instrument.id().symbol.as_str());
    exec["timestamp"] = json!(UnixNanos::from(time * 1_000_000_000).to_rfc3339());
    exec["last_qty"] = json!(0.2);
    exec["last_price"] = json!(30000.0);
    exec["cost"] = json!(6000.0);
    exec["cum_qty"] = json!(0.2);
    exec["cum_cost"] = json!(6000.0);
    exec["avg_price"] = json!(30000.0);
    exec["fees"] = json!([{ "asset": "USDT", "qty": 1.2 }]);
    frame.to_string()
}

/// `O-CLOSE`'s row in `OpenOrders`: the SELL limit of 0.5 at 30000.0 working as
/// `CACHED_SELL_TXID` with `vol_exec` filled.
fn closing_order_open_json(vol_exec: &str, now: u64) -> String {
    let fixture: Value = serde_json::from_str(&load_test_data("http_open_orders.json")).unwrap();
    let mut order = fixture["result"]["open"]["O26VBY-ISGAE-JP5TLU"].clone();
    order["descr"]["type"] = json!("sell");
    order["descr"]["price"] = json!("30000.0");
    order["descr"]["order"] = json!("sell 0.50000000 XBTUSDT @ limit 30000.0");
    order["vol_exec"] = json!(vol_exec);
    order["cost"] = json!((vol_exec.parse::<Decimal>().unwrap() * dec!(30000.0)).to_string());
    order["price"] = json!("30000.0");
    order["opentm"] = json!(now - 600);
    json!({ "error": [], "result": { "open": { CACHED_SELL_TXID: order } } }).to_string()
}

/// When a restored closing order's trade reaches the stream, relative to the client's startup read
/// of the venue.
#[derive(Clone, Copy, Debug)]
enum StartupTrade {
    /// After connect and before the read, whose order and trade reads do not hold it yet while its
    /// balance read does.
    BeforeRead,
    /// During the read, after its trade read and before its balance read, which holds it.
    DuringRead,
    /// Before the read, whose order, trade and balance reads all hold it.
    BeforeReadHoldingIt,
    /// After the read, which does not hold it.
    AfterRead,
    /// After the read, whose order and trade reads do not hold it while its balance read does.
    AfterReadHeldByBalance,
    /// During the read, after its balance read sampled the wallet before the trade and before that
    /// read returns.
    DuringReadAfterBalanceSample,
    /// After the read, none of whose reads hold it although the trade predates its balance read.
    AfterReadLaggedByBalance,
}

/// A restored closing order's trade moves the order and the position once, whichever of the
/// client's startup reads hold it and whenever its frame reaches the stream: a position correction
/// from a balance that holds the trade covers its fill, and a balance without the trade leaves the
/// position to its fill. The fill reaches the engine as a fill report while the read is open or
/// when the trade predates the balance read, and as an order event otherwise.
#[rstest]
#[case::before_read(StartupTrade::BeforeRead)]
#[case::during_read(StartupTrade::DuringRead)]
#[case::before_read_holding_it(StartupTrade::BeforeReadHoldingIt)]
#[case::after_read(StartupTrade::AfterRead)]
#[case::after_read_held_by_balance(StartupTrade::AfterReadHeldByBalance)]
#[case::during_read_after_balance_sample(StartupTrade::DuringReadAfterBalanceSample)]
#[case::after_read_lagged_by_balance(StartupTrade::AfterReadLaggedByBalance)]
#[tokio::test]
async fn test_spot_restored_order_trade_around_the_startup_read_moves_the_position_once(
    #[case] timing: StartupTrade,
) {
    let mut node = spot_node().await;
    let closing_order_id =
        add_cached_closing_order(node.harness.cache(), &node.instrument, node.position_id);
    let now = now_secs();
    let trade = offline_close_fills(now)[0];

    // A wallet without the trade was sampled before it, or lags it
    let (trade_time, wallet) = match timing {
        StartupTrade::AfterRead | StartupTrade::DuringReadAfterBalanceSample => {
            (now + 60, "0.50000000")
        }
        StartupTrade::AfterReadLaggedByBalance => (trade.5, "0.50000000"),
        _ => (trade.5, "0.30000000"),
    };

    let frame = closing_trade_frame(&node.instrument, trade_time);
    let read_holds_it = matches!(timing, StartupTrade::BeforeReadHoldingIt);
    *node.state.spot_open_orders_json.lock().await = Some(closing_order_open_json(
        if read_holds_it {
            "0.20000000"
        } else {
            "0.00000000"
        },
        now,
    ));

    *node.state.trades_history_json.lock().await =
        read_holds_it.then(|| offline_close_trades_json(&[trade]));
    *node.state.spot_balance_json.lock().await = Some(spot_balance_json(&[
        ("ZUSD", "0.0000"),
        ("USDT", "6000.00000000"),
        ("XXBT", wallet),
    ]));
    let tap = connect_tapped_spot_wallet_client(&node.harness, node.addr).await;
    let fill_sent = tap.once_filled();

    match timing {
        StartupTrade::BeforeRead | StartupTrade::BeforeReadHoldingIt => {
            node.state.ws_message_tx.send(frame.clone()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), fill_sent)
                .await
                .expect("the trade's fill was not sent")
                .unwrap();
        }
        StartupTrade::DuringRead | StartupTrade::DuringReadAfterBalanceSample => {
            hold_response_for_message(&node.state, SPOT_BALANCE_PATH, frame.clone(), fill_sent)
                .await;
        }
        StartupTrade::AfterRead
        | StartupTrade::AfterReadHeldByBalance
        | StartupTrade::AfterReadLaggedByBalance => {}
    }

    let mut manager = claiming_manager(&node.harness, false, true, Some(60));
    let mass_status = spot_mass_status(&node.harness, Some(60)).await;
    let result = manager.reconcile_execution_mass_status(&mass_status, node.harness.exec_engine());
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );

    let (reconciled_position, reconciled_fill) = match timing {
        StartupTrade::BeforeRead
        | StartupTrade::DuringRead
        | StartupTrade::AfterReadHeldByBalance => (dec!(0.3), dec!(0.0)),
        StartupTrade::BeforeReadHoldingIt => (dec!(0.3), dec!(0.2)),
        StartupTrade::AfterRead
        | StartupTrade::DuringReadAfterBalanceSample
        | StartupTrade::AfterReadLaggedByBalance => (dec!(0.5), dec!(0.0)),
    };

    {
        let cache = node.harness.cache().borrow();
        assert_eq!(
            (
                signed_open_qty(&cache, node.instrument.id()),
                cache
                    .order(&closing_order_id)
                    .unwrap()
                    .filled_qty()
                    .as_decimal(),
            ),
            (reconciled_position, reconciled_fill),
        );
    }

    if matches!(
        timing,
        StartupTrade::AfterRead
            | StartupTrade::AfterReadHeldByBalance
            | StartupTrade::AfterReadLaggedByBalance
    ) {
        node.state.ws_message_tx.send(frame).unwrap();
    }

    let traded = node
        .harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&closing_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    node.harness.pump_for(Duration::from_millis(300)).await;

    let fill_reported = !matches!(timing, StartupTrade::AfterRead);
    let trade_id = TradeId::from(CLOSE_TRADE_IDS[0]);
    let cache = node.harness.cache().borrow();
    let closing = cache.order(&closing_order_id).unwrap();
    assert!(traded, "no fill applied: {:?}", node.harness.routed());
    assert_eq!(signed_open_qty(&cache, node.instrument.id()), dec!(0.3));
    let corrections: Vec<(OrderSide, Decimal)> =
        reconciliation_orders(&cache, node.instrument.id())
            .iter()
            .map(|order| (order.order_side(), order.filled_qty().as_decimal()))
            .collect();

    let expected_corrections = match timing {
        StartupTrade::BeforeRead
        | StartupTrade::DuringRead
        | StartupTrade::AfterReadHeldByBalance => {
            vec![(OrderSide::Sell, dec!(0.2))]
        }
        StartupTrade::BeforeReadHoldingIt
        | StartupTrade::AfterRead
        | StartupTrade::DuringReadAfterBalanceSample
        | StartupTrade::AfterReadLaggedByBalance => Vec::new(),
    };

    assert_eq!(corrections, expected_corrections);
    assert_eq!(
        (
            closing.status(),
            closing.filled_qty().as_decimal(),
            closing.leaves_qty().as_decimal(),
        ),
        (OrderStatus::PartiallyFilled, dec!(0.2), dec!(0.3)),
    );
    assert_eq!(closing.trade_ids(), [&trade_id]);
    assert_eq!(applied_fills(&closing), [(trade_id, fill_reported)]);
    assert_eq!(
        tap.fills(),
        [if fill_reported {
            SentFill::Report(trade_id)
        } else {
            SentFill::Event(trade_id)
        }],
    );
}

/// A startup read that fails ends the read, so a restored order's later trade applies as an order
/// event.
#[rstest]
#[tokio::test]
async fn test_spot_failed_startup_read_ends_the_startup_read() {
    let mut node = spot_node().await;
    let closing_order_id =
        add_cached_closing_order(node.harness.cache(), &node.instrument, node.position_id);
    let now = now_secs();
    *node.state.spot_open_orders_json.lock().await =
        Some(closing_order_open_json("0.00000000", now));
    *node.state.spot_balance_json.lock().await =
        Some(r#"{"error":["EGeneral:Internal error"]}"#.to_string());
    let tap = connect_tapped_spot_wallet_client(&node.harness, node.addr).await;

    let result = try_spot_mass_status(&node.harness, Some(60)).await;
    assert!(result.is_err(), "{result:?}");
    node.state
        .ws_message_tx
        .send(closing_trade_frame(&node.instrument, now - 5))
        .unwrap();

    let traded = node
        .harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&closing_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    node.harness.pump_for(Duration::from_millis(300)).await;

    let trade_id = TradeId::from(CLOSE_TRADE_IDS[0]);
    let cache = node.harness.cache().borrow();
    assert!(traded, "no fill applied: {:?}", node.harness.routed());
    assert_eq!(tap.fills(), [SentFill::Event(trade_id)]);
    assert_eq!(
        applied_fills(&cache.order(&closing_order_id).unwrap()),
        [(trade_id, false)],
    );
}

/// The trading command a client handles first after connect.
#[derive(Clone, Copy, Debug)]
enum FirstCommand {
    Submit,
    SubmitList,
    Modify,
    Cancel,
    CancelAll,
    BatchCancel,
}

/// The client's first trading command ends its startup read, since the trader sends commands only
/// after startup reconciliation, so with reconciliation off a restored order's later trade applies
/// as an order event.
#[rstest]
#[case::submit(FirstCommand::Submit)]
#[case::submit_list(FirstCommand::SubmitList)]
#[case::modify(FirstCommand::Modify)]
#[case::cancel(FirstCommand::Cancel)]
#[case::cancel_all(FirstCommand::CancelAll)]
#[case::batch_cancel(FirstCommand::BatchCancel)]
#[tokio::test]
async fn test_spot_first_trading_command_ends_the_startup_read(#[case] command: FirstCommand) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let restored = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = restored.client_order_id();
    let venue_order_id = VenueOrderId::from(RESTORED_VENUE_ORDER_ID);
    connect_restarted_spot_client(&harness, addr, false).await;

    let new_orders = [
        add_spot_limit_order_to_cache(harness.cache(), ClientOrderId::from("O-NEW-1")),
        add_spot_limit_order_to_cache(harness.cache(), ClientOrderId::from("O-NEW-2")),
    ];

    let cancel = || spot_cancel_order_command(client_order_id, venue_order_id);

    {
        let engine = harness.exec_engine().borrow();
        let client = engine.get_client(&KRAKEN_CLIENT_ID).unwrap();
        match command {
            FirstCommand::Submit => client.submit_order(submit_order_command(&new_orders[0])),
            FirstCommand::SubmitList => client.submit_order_list(submit_order_list_command(
                "OL-NEW",
                test_spot_instrument_id(),
                &new_orders,
            )),
            FirstCommand::Modify => {
                client.modify_order(modify_order_command(&restored, venue_order_id))
            }
            FirstCommand::Cancel => client.cancel_order(cancel()),
            FirstCommand::CancelAll => client.cancel_all_orders(spot_cancel_all_orders_command()),
            FirstCommand::BatchCancel => {
                client.batch_cancel_orders(spot_batch_cancel_command(vec![cancel()]))
            }
        }
        .unwrap();
    }

    let frame = restored_order_trade_frame(&instrument, None);

    fill_restored_order(&mut harness, &state, frame, client_order_id).await;

    assert_eq!(
        applied_fills(&harness.cache().borrow().order(&client_order_id).unwrap()),
        [(TradeId::from(RESTORED_TRADE_ID), false)],
    );
}

/// The trade that filled 0.4 of the restored order before the restart, as the cache holds it.
const RESTORED_CACHED_TRADE_ID: &str = "TCACHE-AAAAA-000001";

/// The trade that filled 0.3 of the restored order while the node was down.
const RESTORED_OFFLINE_TRADE_ID: &str = "TOFFLN-AAAAA-000002";

/// What the venue read at startup holds for a restored order that filled further while the node
/// was down.
#[derive(Clone, Copy, Debug)]
enum OfflineFill {
    /// Open with 0.7 filled, and the offline fill among the trades read.
    Reported,
    /// Open with 0.7 filled, and no trades read, as when the fills predate the lookback: the
    /// engine infers the offline fill once the order's `filled` frame closes it.
    Inferred,
    /// Closed with 1.0 filled, and all three trades read: the final trade's frame was still in
    /// flight when the node read the venue.
    Completed,
}

/// Kraken's order row for the restored order, a SELL limit of `vol` at 26599.9 with `vol_exec`
/// filled, in an `OpenOrders` result or, when `closed`, a `ClosedOrders` result.
fn restored_order_rows_json(vol: &str, vol_exec: &str, closed: bool, now: u64) -> String {
    let fixture: Value = serde_json::from_str(&load_test_data("http_open_orders.json")).unwrap();
    let mut order = fixture["result"]["open"]["O26VBY-ISGAE-JP5TLU"].clone();
    let filled = vol_exec.parse::<Decimal>().unwrap();
    order["descr"]["type"] = json!("sell");
    order["descr"]["price"] = json!("26599.9");
    order["descr"]["order"] = json!(format!("sell {vol} XBTUSDT @ limit 26599.9"));
    order["vol"] = json!(vol);
    order["vol_exec"] = json!(vol_exec);
    order["cost"] = json!((filled * dec!(26599.9)).to_string());
    order["price"] = json!("26599.9");
    order["opentm"] = json!(now - 3_000);
    if closed {
        order["status"] = json!("closed");
        order["closetm"] = json!(now - 60);
        json!({ "error": [], "result": { "closed": { RESTORED_VENUE_ORDER_ID: order }, "count": 1 } })
    } else {
        json!({ "error": [], "result": { "open": { RESTORED_VENUE_ORDER_ID: order } } })
    }
    .to_string()
}

/// One `TradesHistory` page of the restored order's `trades` at 26599.9, each a trade ID, a
/// volume and its age in seconds.
fn restored_order_trades_json(trades: &[(&str, &str, u64)], now: u64) -> String {
    let rows: serde_json::Map<String, Value> = trades
        .iter()
        .zip(3001..)
        .map(|((txid, vol, age), trade_id)| {
            let cost = vol.parse::<Decimal>().unwrap() * dec!(26599.9);
            let trade = json!({
                "ordertxid": RESTORED_VENUE_ORDER_ID,
                "postxid": "TKH2SE-M7IF5-CFI7LT",
                "pair": "XBTUSDT",
                "time": now - age,
                "type": "sell",
                "ordertype": "limit",
                "price": "26599.9",
                "cost": cost.to_string(),
                "fee": "0.00000",
                "vol": vol,
                "margin": "0.00000",
                "misc": "",
                "trade_id": trade_id,
                "maker": true,
                "ledgers": [format!("LRESTO-AAAAA-{trade_id}")]
            });
            ((*txid).to_string(), trade)
        })
        .collect();

    json!({ "error": [], "result": { "trades": rows, "count": trades.len() } }).to_string()
}

/// Kraken's documented `trade` frame as a fill of `last_qty` of `RESTORED_VENUE_ORDER_ID` on
/// `instrument` at 26599.9 under `exec_id`, bringing `cum_qty` to `cum_qty`. As Kraken sends it, a
/// trade that completes the order still states `partially_filled`.
fn restored_order_trade(
    instrument: &InstrumentAny,
    exec_id: &str,
    last_qty: Decimal,
    cum_qty: Decimal,
) -> String {
    let mut trade: Value =
        serde_json::from_str(&restored_order_trade_frame(instrument, None)).unwrap();
    let exec = &mut trade["data"][0];
    let cost = |qty: Decimal| json!((qty * dec!(26599.9)).to_string().parse::<f64>().unwrap());
    exec["exec_id"] = json!(exec_id);
    exec["last_qty"] = json!(last_qty.to_string().parse::<f64>().unwrap());
    exec["cost"] = cost(last_qty);
    exec["cum_qty"] = json!(cum_qty.to_string().parse::<f64>().unwrap());
    exec["cum_cost"] = cost(cum_qty);
    assert_eq!(exec["order_status"], json!("partially_filled"));
    trade.to_string()
}

/// Kraken's `filled` frame for `RESTORED_VENUE_ORDER_ID` at `cum_qty`, which carries no fill.
fn restored_order_filled_frame(cum_qty: Decimal) -> String {
    json!({
        "channel": "executions",
        "type": "update",
        "data": [{
            "order_id": RESTORED_VENUE_ORDER_ID,
            "exec_type": "filled",
            "timestamp": "2023-09-22T10:33:05.709993Z",
            "order_status": "filled",
            "order_userref": 3,
            "cum_qty": cum_qty.to_string().parse::<f64>().unwrap(),
            "cum_cost": (cum_qty * dec!(26599.9)).to_string().parse::<f64>().unwrap(),
            "avg_price": 26599.9,
            "fee_usd_equiv": 0.0
        }],
        "sequence": 11
    })
    .to_string()
}

/// The restored order's final trade frame, a 0.3 fill that brings `cum_qty` to 1.0, then Kraken's
/// `filled` frame.
fn restored_order_final_frames(instrument: &InstrumentAny) -> [String; 2] {
    [
        restored_order_trade(instrument, RESTORED_TRADE_ID, dec!(0.3), dec!(1.0)),
        restored_order_filled_frame(dec!(1.0)),
    ]
}

/// A 0.4 fill at 26599.9 under `RESTORED_CACHED_TRADE_ID` of `client_order_id`, as `cache` holds it.
fn restored_order_cached_fill(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
) -> OrderEventAny {
    let order = cache
        .borrow()
        .order(&client_order_id)
        .map(|order| order.clone())
        .unwrap();
    TestOrderEventStubs::filled(
        &order,
        instrument,
        Some(TradeId::from(RESTORED_CACHED_TRADE_ID)),
        None,
        Some(Price::from_decimal_dp(dec!(26599.9), instrument.price_precision()).unwrap()),
        Some(Quantity::from_decimal_dp(dec!(0.4), instrument.size_precision()).unwrap()),
        None,
        None,
        None,
        Some(test_account_id()),
    )
}

/// An order restored with 0.4 filled, which filled 0.3 more while the node was down, completes
/// with each fill applied once: startup reconciliation applies the offline fill a trade read holds,
/// and its final trade then completes it. Reconciliation infers no fill from the open row when no
/// trade read holds the offline fill, and the order's `filled` frame reports the cumulative
/// quantity the stream did not count, so the engine infers that fill as the order closes. An order
/// the startup read reports closed has left dispatch, so its final trade reaches the engine as a
/// fill report and its `filled` frame is skipped.
#[rstest]
#[case::offline_fill_reported(OfflineFill::Reported)]
#[case::offline_fill_inferred(OfflineFill::Inferred)]
#[case::final_trade_reported(OfflineFill::Completed)]
#[tokio::test]
async fn test_spot_restored_order_completes_with_each_offline_fill_applied_once(
    #[case] offline: OfflineFill,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    let cached_fill = restored_order_cached_fill(harness.cache(), &instrument, client_order_id);
    harness
        .cache()
        .borrow_mut()
        .update_order(&cached_fill)
        .unwrap();
    connect_restarted_spot_client(&harness, addr, false).await;

    let now = now_secs();

    let trades = [
        (RESTORED_CACHED_TRADE_ID, "0.40000000", 2_400),
        (RESTORED_OFFLINE_TRADE_ID, "0.30000000", 600),
        (RESTORED_TRADE_ID, "0.30000000", 120),
    ];

    let (open_rows, closed_rows, trade_rows, reconciled_qty) = match offline {
        OfflineFill::Reported => (
            restored_order_rows_json("1.00000000", "0.70000000", false, now),
            None,
            Some(restored_order_trades_json(&trades[..2], now)),
            dec!(0.7),
        ),
        OfflineFill::Inferred => (
            restored_order_rows_json("1.00000000", "0.70000000", false, now),
            None,
            None,
            dec!(0.4),
        ),
        OfflineFill::Completed => (
            EMPTY_SPOT_OPEN_ORDERS.to_string(),
            Some(restored_order_rows_json(
                "1.00000000",
                "1.00000000",
                true,
                now,
            )),
            Some(restored_order_trades_json(&trades, now)),
            dec!(1.0),
        ),
    };

    *state.spot_open_orders_json.lock().await = Some(open_rows);
    *state.closed_orders_json.lock().await = closed_rows;
    *state.trades_history_json.lock().await = trade_rows;
    let mut manager = claiming_manager(&harness, false, true, Some(60));
    let mass_status = spot_mass_status(&harness, Some(60)).await;
    manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
    assert_filled_qty(&harness.cache().borrow(), &client_order_id, reconciled_qty);

    for frame in restored_order_final_frames(&instrument) {
        state.ws_message_tx.send(frame).unwrap();
    }

    let routed = harness
        .pump_until_routed(Duration::from_secs(5), RoutedKind::Report)
        .await;
    assert!(routed, "final frames not routed: {:?}", harness.routed());
    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    assert_order_status(&cache, &client_order_id, OrderStatus::Filled);
    assert_filled_qty(&cache, &client_order_id, dec!(1.0));
    let mut trade_ids: Vec<String> = cache
        .order(&client_order_id)
        .unwrap()
        .trade_ids()
        .iter()
        .map(ToString::to_string)
        .collect();
    trade_ids.sort();

    if matches!(offline, OfflineFill::Inferred) {
        assert_eq!(trade_ids.len(), 3, "{trade_ids:?}");
        assert!(
            trade_ids.iter().any(|i| i == RESTORED_CACHED_TRADE_ID)
                && trade_ids.iter().any(|i| i == RESTORED_TRADE_ID)
                && !trade_ids.iter().any(|i| i == RESTORED_OFFLINE_TRADE_ID),
            "{trade_ids:?}"
        );
    } else {
        assert_eq!(
            trade_ids,
            [
                RESTORED_CACHED_TRADE_ID,
                RESTORED_TRADE_ID,
                RESTORED_OFFLINE_TRADE_ID,
            ]
        );
    }

    let routed: Vec<RoutedKind> = harness
        .routed()
        .iter()
        .copied()
        .filter(|kind| *kind != RoutedKind::Account)
        .collect();

    let expected_routes = match offline {
        OfflineFill::Reported | OfflineFill::Inferred => {
            vec![RoutedKind::Order, RoutedKind::Report]
        }
        OfflineFill::Completed => vec![RoutedKind::Report],
    };

    assert_eq!(routed, expected_routes);
}

/// A restored order whose fill no trade read holds, such as one older than the lookback, takes that
/// fill when Kraken cancels or expires it: the frame states a cumulative quantity beyond the fills
/// the stream delivered, so the engine infers them as it closes the order.
#[rstest]
#[case::canceled("canceled", OrderStatus::Canceled)]
#[case::expired("expired", OrderStatus::Expired)]
#[tokio::test]
async fn test_spot_restored_order_closed_by_kraken_takes_the_fill_its_frame_counts(
    #[case] closed: &str,
    #[case] expected: OrderStatus,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    let cached_fill = restored_order_cached_fill(harness.cache(), &instrument, client_order_id);
    harness
        .cache()
        .borrow_mut()
        .update_order(&cached_fill)
        .unwrap();
    connect_restarted_spot_client(&harness, addr, false).await;
    *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
        "1.00000000",
        "0.70000000",
        false,
        now_secs(),
    ));
    let mut manager = claiming_manager(&harness, false, true, Some(60));
    let mass_status = spot_mass_status(&harness, Some(60)).await;
    manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
    assert_filled_qty(&harness.cache().borrow(), &client_order_id, dec!(0.4));

    let frame = captured_restored_order_frame(4, |exec| {
        exec["exec_type"] = json!(closed);
        exec["order_status"] = json!(closed);
        exec["cum_qty"] = json!(0.7);
        exec["cum_cost"] = json!(18619.93);
        exec["avg_price"] = json!(26599.9);
    });

    state.ws_message_tx.send(frame).unwrap();

    let settled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.is_closed())
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert!(settled, "order not closed: {:?}", harness.routed());
    assert_eq!(
        (order.status(), order.filled_qty().as_decimal()),
        (expected, dec!(0.7)),
    );
    let trade_ids = order.trade_ids();
    assert_eq!(trade_ids.len(), 2, "{trade_ids:?}");
    assert!(trade_ids.contains(&&TradeId::from(RESTORED_CACHED_TRADE_ID)));
    assert!(!trade_ids.contains(&&TradeId::from(RESTORED_OFFLINE_TRADE_ID)));
}

/// How startup reconciliation skips a restored order that filled further while the node was down.
#[derive(Clone, Copy, Debug)]
enum SkippedReconciliation {
    /// Startup reconciliation is off, so no mass status runs.
    Disabled,
    /// The mass status runs, and the order is in `filtered_client_order_ids`.
    Filtered,
}

/// A restored order that filled further while the node was down, which startup reconciliation
/// skips, closes at Kraken's cumulative quantity on its `filled` frame: the engine infers the fill
/// the stream did not deliver, also when Kraken reduced the order to what filled.
#[rstest]
#[case::disabled(SkippedReconciliation::Disabled, dec!(1.0))]
#[case::filtered(SkippedReconciliation::Filtered, dec!(1.0))]
#[case::disabled_reduced(SkippedReconciliation::Disabled, dec!(0.8))]
#[tokio::test]
async fn test_spot_restored_order_skipped_by_reconciliation_closes_at_its_cumulative_quantity(
    #[case] skipped: SkippedReconciliation,
    #[case] cum_qty: Decimal,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    let cached_fill = restored_order_cached_fill(harness.cache(), &instrument, client_order_id);
    harness
        .cache()
        .borrow_mut()
        .update_order(&cached_fill)
        .unwrap();

    // Kraken states the order it reduced in the open-orders snapshot asked for at connect
    if cum_qty != dec!(1.0) {
        *state.ws_executions_snapshot.lock().await =
            Some(captured_restored_order_frame(3, |exec| {
                exec["symbol"] = json!(instrument.id().symbol.as_str());
                exec["side"] = json!("sell");
                exec["order_qty"] = json!(cum_qty.to_string().parse::<f64>().unwrap());
                exec["limit_price"] = json!(26599.9);
                exec["order_status"] = json!("partially_filled");
                exec["cum_qty"] = json!(0.7);
            }));
    }

    connect_restarted_spot_client(&harness, addr, false).await;
    wait_for_executions_subscriptions(&state, 1).await;

    if matches!(skipped, SkippedReconciliation::Filtered) {
        let now = now_secs();

        let trades = [
            (RESTORED_CACHED_TRADE_ID, "0.40000000", 2_400),
            (RESTORED_OFFLINE_TRADE_ID, "0.30000000", 600),
        ];

        *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
            "1.00000000",
            "0.70000000",
            false,
            now,
        ));
        *state.trades_history_json.lock().await = Some(restored_order_trades_json(&trades, now));

        let mut manager = spot_manager(
            &harness,
            ExecutionManagerConfig {
                filtered_client_order_ids: [client_order_id].into_iter().collect(),
                ..startup_manager_config(true, Some(60))
            },
        );

        let mass_status = spot_mass_status(&harness, Some(60)).await;
        manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
        assert_filled_qty(&harness.cache().borrow(), &client_order_id, dec!(0.4));
    }

    for frame in [
        restored_order_trade(&instrument, RESTORED_TRADE_ID, cum_qty - dec!(0.7), cum_qty),
        restored_order_filled_frame(cum_qty),
    ] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let closed = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.is_closed())
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(
        closed,
        "order left {:?}: {:?}",
        cached.status(),
        cached.events()
    );
    assert_eq!(
        (
            cached.status(),
            cached.quantity().as_decimal(),
            cached.filled_qty().as_decimal(),
        ),
        (OrderStatus::Filled, cum_qty, cum_qty),
    );
    let trade_ids: Vec<String> = cached.trade_ids().iter().map(ToString::to_string).collect();
    assert_eq!(trade_ids.len(), 3, "{trade_ids:?}");
    assert!(
        trade_ids.iter().any(|i| i == RESTORED_CACHED_TRADE_ID)
            && trade_ids.iter().any(|i| i == RESTORED_TRADE_ID)
            && !trade_ids.iter().any(|i| i == RESTORED_OFFLINE_TRADE_ID),
        "{trade_ids:?}"
    );
}

/// What a restored order does after startup reconciliation applies a resize Kraken made while the
/// node was down.
#[derive(Clone, Copy, Debug)]
enum AfterOfflineResize {
    /// A WebSocket modify of its price alone.
    WsReprice,
    /// A REST modify of its price alone, then its `amended` frame, which states no `order_qty`.
    RestReprice,
    /// Two trades of 1.0, then its `filled` frame.
    Fills,
}

/// What Kraken states for a restored order of 1.0 that it resized while the node was down, in its
/// open-orders snapshot at subscription and in the client's startup read of the open orders, and
/// what reaches the order's dispatch while that read is in flight.
#[derive(Clone, Copy, Debug)]
enum OfflineResizeRead {
    /// The order at 2.0, with nothing in flight.
    Resized,
    /// The order at 1.5, stated before an amendment back to 1.0 whose `amended` frame reaches
    /// dispatch while the read is in flight.
    AmendedBack,
}

/// A restored order that Kraken resized while the node was down keeps the latest quantity Kraken
/// states for it: the 2.0 startup reconciliation applies, or the 1.0 of an amendment whose frame
/// reaches dispatch while the read stating 1.5 is in flight. A modify of its price alone leaves
/// it, and its trades complete the order at 2.0 as order events.
#[rstest]
#[case::ws_reprice(AfterOfflineResize::WsReprice, OfflineResizeRead::Resized)]
#[case::rest_reprice(AfterOfflineResize::RestReprice, OfflineResizeRead::Resized)]
#[case::fills(AfterOfflineResize::Fills, OfflineResizeRead::Resized)]
#[case::ws_reprice_after_amend_back(AfterOfflineResize::WsReprice, OfflineResizeRead::AmendedBack)]
#[case::rest_reprice_after_amend_back(
    AfterOfflineResize::RestReprice,
    OfflineResizeRead::AmendedBack
)]
#[tokio::test]
async fn test_spot_restored_order_resized_offline_keeps_its_reconciled_quantity(
    #[case] after: AfterOfflineResize,
    #[case] read: OfflineResizeRead,
) {
    const FIRST_TRADE_ID: &str = "TOFRS1-AAAAA-000001";
    const SECOND_TRADE_ID: &str = "TOFRS2-AAAAA-000002";
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = order.client_order_id();
    let use_ws_trade = matches!(after, AfterOfflineResize::WsReprice);

    let (venue_qty, read_qty, kept_qty) = match read {
        OfflineResizeRead::Resized => (2.0, "2.00000000", dec!(2.0)),
        OfflineResizeRead::AmendedBack => (1.5, "1.50000000", dec!(1.0)),
    };

    *state.ws_executions_snapshot.lock().await =
        Some(restored_order_snapshot_entry(&instrument, venue_qty, None));
    let tap = connect_tapped(connect_restarted_spot_client(&harness, addr, use_ws_trade)).await;
    wait_for_executions_subscriptions(&state, 1).await;
    *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
        read_qty,
        "0.00000000",
        false,
        now_secs(),
    ));

    if matches!(read, OfflineResizeRead::AmendedBack) {
        let amended_back = captured_restored_order_frame(2, |exec| {
            exec["order_qty"] = json!(1.0);
            exec["limit_price"] = json!(26599.9);
        });

        let dispatched = tap.once(|event| {
            matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _))
                    if report.quantity.as_decimal() == dec!(1.0)
            )
        });

        hold_response_for_message(&state, SPOT_OPEN_ORDERS_PATH, amended_back, dispatched).await;
    }

    let mut manager = claiming_manager(&harness, false, true, Some(60));
    let mass_status = spot_mass_status(&harness, Some(60)).await;
    manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
    harness.pump_for(Duration::from_millis(300)).await;
    assert_eq!(
        fill_state(&harness.cache().borrow(), &client_order_id),
        FillState::new(OrderStatus::Accepted, kept_qty, dec!(0.0), &[]),
    );
    let routed_by_reconciliation = harness.routed().len();
    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();
    match after {
        AfterOfflineResize::WsReprice => harness.modify_via_risk(&order, Some(price), None),
        AfterOfflineResize::RestReprice => {
            harness.modify_via_risk(&order, Some(price), None);
            wait_for_count(&state.modify_request_count, 1).await;

            let frame = captured_restored_order_frame(2, |exec| {
                exec["limit_price"] = json!(26700.0);
                exec.as_object_mut().unwrap().remove("order_qty");
            });

            state.ws_message_tx.send(frame).unwrap();
        }
        AfterOfflineResize::Fills => {
            for frame in [
                restored_order_trade(&instrument, FIRST_TRADE_ID, dec!(1.0), dec!(1.0)),
                restored_order_trade(&instrument, SECOND_TRADE_ID, dec!(1.0), dec!(2.0)),
                restored_order_filled_frame(dec!(2.0)),
            ] {
                state.ws_message_tx.send(frame).unwrap();
            }
        }
    }

    let settled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| match after {
                    AfterOfflineResize::Fills => order.is_closed(),
                    _ => order.status() != OrderStatus::PendingUpdate,
                })
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(
        settled,
        "order left {:?}: {:?}",
        cached.status(),
        cached.events()
    );

    match after {
        AfterOfflineResize::WsReprice | AfterOfflineResize::RestReprice => assert_eq!(
            (
                cached.status(),
                cached.quantity().as_decimal(),
                cached.price()
            ),
            (OrderStatus::Accepted, kept_qty, Some(price)),
        ),
        AfterOfflineResize::Fills => {
            assert_eq!(
                (
                    cached.status(),
                    cached.quantity().as_decimal(),
                    cached.filled_qty().as_decimal(),
                ),
                (OrderStatus::Filled, dec!(2.0), dec!(2.0)),
            );
            assert_eq!(
                cached.trade_ids(),
                [
                    &TradeId::from(FIRST_TRADE_ID),
                    &TradeId::from(SECOND_TRADE_ID)
                ],
            );
            assert_tracked_used_events(&harness.routed()[routed_by_reconciliation..]);
        }
    }
}

/// What the client's startup read of the open orders states for a restored order of 1.0 that
/// Kraken resized to 2.0 while the node was down, read while the order's first trade of 1.0 is in
/// flight.
#[derive(Clone, Copy, Debug)]
enum ResizedOrderRead {
    /// The order with none filled and no trades, read before the trade.
    BeforeFirstTrade,
    /// The order with 1.0 filled and the trade among the trades read, read after the trade.
    AfterFirstTrade,
}

/// A restored order that Kraken resized from 1.0 to 2.0 while the node was down, and states at 2.0
/// in any open-orders snapshot the client asks for, stays working at 2.0 after a first trade of 1.0
/// whose frame reaches dispatch before the client's startup read of the open orders returns,
/// whether the read states the order before or after that trade, and its second trade and `filled`
/// frame complete it at 2.0 with each venue trade, also when startup reconciliation skips the order.
#[rstest]
#[case::read_before_trade(None, Some(ResizedOrderRead::BeforeFirstTrade))]
#[case::read_after_trade(None, Some(ResizedOrderRead::AfterFirstTrade))]
#[case::filtered_read_before_trade(
    Some(SkippedReconciliation::Filtered),
    Some(ResizedOrderRead::BeforeFirstTrade)
)]
#[case::filtered_read_after_trade(
    Some(SkippedReconciliation::Filtered),
    Some(ResizedOrderRead::AfterFirstTrade)
)]
#[case::disabled(Some(SkippedReconciliation::Disabled), None)]
#[tokio::test]
async fn test_spot_restored_order_resized_offline_completes_after_a_trade_during_the_startup_read(
    #[case] skipped: Option<SkippedReconciliation>,
    #[case] read: Option<ResizedOrderRead>,
) {
    const FIRST_TRADE_ID: &str = "TOFRS1-AAAAA-000001";
    const SECOND_TRADE_ID: &str = "TOFRS2-AAAAA-000002";
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    *state.ws_executions_snapshot.lock().await =
        Some(restored_order_snapshot_entry(&instrument, 2.0, None));
    let tap = connect_tapped(connect_restarted_spot_client(&harness, addr, false)).await;
    wait_for_executions_subscriptions(&state, 1).await;
    let first_trade = restored_order_trade(&instrument, FIRST_TRADE_ID, dec!(1.0), dec!(1.0));
    let first_trade_sent = tap.once_filled();

    match read {
        Some(read) => {
            let now = now_secs();

            let (vol_exec, trade_rows) = match read {
                ResizedOrderRead::BeforeFirstTrade => ("0.00000000", None),
                ResizedOrderRead::AfterFirstTrade => (
                    "1.00000000",
                    Some(restored_order_trades_json(
                        &[(FIRST_TRADE_ID, "1.00000000", 30)],
                        now,
                    )),
                ),
            };

            *state.spot_open_orders_json.lock().await =
                Some(restored_order_rows_json("2.00000000", vol_exec, false, now));
            *state.trades_history_json.lock().await = trade_rows;
            hold_response_for_message(&state, SPOT_OPEN_ORDERS_PATH, first_trade, first_trade_sent)
                .await;
            let filtered = matches!(skipped, Some(SkippedReconciliation::Filtered));

            let mut manager = spot_manager(
                &harness,
                ExecutionManagerConfig {
                    filtered_client_order_ids: filtered
                        .then_some(client_order_id)
                        .into_iter()
                        .collect(),
                    ..startup_manager_config(true, Some(60))
                },
            );

            let mass_status = spot_mass_status(&harness, Some(60)).await;
            manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
        }
        None => {
            state.ws_message_tx.send(first_trade).unwrap();
            tokio::time::timeout(Duration::from_secs(5), first_trade_sent)
                .await
                .expect("the first trade's fill was not sent")
                .unwrap();
        }
    }

    let traded = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;
    let after_first_trade = fill_state(&harness.cache().borrow(), &client_order_id);
    assert!(traded, "first trade not applied: {after_first_trade:?}");
    assert_eq!(
        after_first_trade,
        FillState::new(
            OrderStatus::PartiallyFilled,
            dec!(2.0),
            dec!(1.0),
            &[FIRST_TRADE_ID],
        ),
    );

    for frame in [
        restored_order_trade(&instrument, SECOND_TRADE_ID, dec!(1.0), dec!(2.0)),
        restored_order_filled_frame(dec!(2.0)),
    ] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let closed = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.is_closed() && order.trade_ids().len() > 1)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let completed = fill_state(&harness.cache().borrow(), &client_order_id);
    assert!(closed, "second trade not applied: {completed:?}");
    assert_eq!(
        completed,
        FillState::new(
            OrderStatus::Filled,
            dec!(2.0),
            dec!(2.0),
            &[FIRST_TRADE_ID, SECOND_TRADE_ID],
        ),
    );
}

/// A restored order that Kraken resized from 1.0 to 2.0 while the node was down, whose open-orders
/// snapshot reaches dispatch only after the client's startup read, is at 2.0 before its first trade,
/// whether startup reconciliation applied the resize or filtered the order out, and its trades then
/// complete it at 2.0 with each venue trade, each applied once.
#[rstest]
#[case::reconciled(false)]
#[case::filtered(true)]
#[tokio::test]
async fn test_spot_restored_order_resized_offline_takes_its_snapshot_after_the_startup_read(
    #[case] filtered: bool,
) {
    const FIRST_TRADE_ID: &str = "TOFRS1-AAAAA-000001";
    const SECOND_TRADE_ID: &str = "TOFRS2-AAAAA-000002";
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;
    wait_for_executions_subscriptions(&state, 1).await;
    *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
        "2.00000000",
        "0.00000000",
        false,
        now_secs(),
    ));

    let mut manager = spot_manager(
        &harness,
        ExecutionManagerConfig {
            filtered_client_order_ids: filtered.then_some(client_order_id).into_iter().collect(),
            ..startup_manager_config(true, Some(60))
        },
    );

    let mass_status = spot_mass_status(&harness, Some(60)).await;
    manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
    harness.pump_for(Duration::from_millis(300)).await;
    assert_eq!(
        fill_state(&harness.cache().borrow(), &client_order_id),
        FillState::new(
            OrderStatus::Accepted,
            if filtered { dec!(1.0) } else { dec!(2.0) },
            dec!(0.0),
            &[],
        ),
    );

    for frame in [
        restored_order_snapshot_entry(&instrument, 2.0, None),
        restored_order_trade(&instrument, FIRST_TRADE_ID, dec!(1.0), dec!(1.0)),
    ] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let traded = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;
    let after_first_trade = fill_state(&harness.cache().borrow(), &client_order_id);
    assert!(traded, "first trade not applied: {after_first_trade:?}");
    assert_eq!(
        after_first_trade,
        FillState::new(
            OrderStatus::PartiallyFilled,
            dec!(2.0),
            dec!(1.0),
            &[FIRST_TRADE_ID],
        ),
    );

    for frame in [
        restored_order_trade(&instrument, SECOND_TRADE_ID, dec!(1.0), dec!(2.0)),
        restored_order_filled_frame(dec!(2.0)),
    ] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let closed = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.is_closed() && order.trade_ids().len() > 1)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let completed = fill_state(&cache, &client_order_id);
    assert!(closed, "second trade not applied: {completed:?}");
    assert_eq!(
        completed,
        FillState::new(
            OrderStatus::Filled,
            dec!(2.0),
            dec!(2.0),
            &[FIRST_TRADE_ID, SECOND_TRADE_ID],
        ),
    );
    let mut expected_events = vec![
        OrderEventType::Initialized,
        OrderEventType::Submitted,
        OrderEventType::Accepted,
        OrderEventType::Updated,
    ];

    if !filtered {
        expected_events.push(OrderEventType::Updated);
    }

    expected_events.extend([OrderEventType::Filled, OrderEventType::Filled]);
    assert_eq!(
        event_types(&cache.order(&client_order_id).unwrap()),
        expected_events,
    );
}

/// When the frame of a restored order's trade reaches dispatch, relative to the client's startup
/// read of the open orders.
#[derive(Clone, Copy, Debug)]
enum RowCountedTrade {
    /// While the read is in flight, which reads the order's row after the trade.
    DuringReadAfterTrade,
    /// While the read is in flight, which reads the order's row before the trade.
    DuringReadBeforeTrade,
    /// After the startup mass status returns, whose row counts the trade.
    AfterMassStatus,
}

/// A restored order's fill that no trade read holds applies once under its venue trade ID,
/// whenever its frame reaches dispatch: startup reconciliation applies it when the frame arrives
/// during the client's startup read, the read's row counts it and the order is not filtered out,
/// and the frame applies it otherwise, since startup reconciliation infers no fill from an open row.
#[rstest]
#[case::during_read_after_trade(RowCountedTrade::DuringReadAfterTrade, false)]
#[case::during_read_before_trade(RowCountedTrade::DuringReadBeforeTrade, false)]
#[case::filtered_during_read_after_trade(RowCountedTrade::DuringReadAfterTrade, true)]
#[case::after_mass_status(RowCountedTrade::AfterMassStatus, false)]
#[tokio::test]
async fn test_spot_restored_order_fill_missing_from_trade_history_applies_once_under_its_trade_id(
    #[case] timing: RowCountedTrade,
    #[case] filtered: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    let tap = connect_tapped(connect_restarted_spot_client(&harness, addr, false)).await;
    let now = now_secs();
    let mut frame: Value =
        serde_json::from_str(&restored_order_trade_frame(&instrument, None)).unwrap();

    let vol_exec = match timing {
        RowCountedTrade::DuringReadAfterTrade | RowCountedTrade::AfterMassStatus => "0.40000000",
        RowCountedTrade::DuringReadBeforeTrade => {
            // A row without the trade was read before it
            frame["data"][0]["timestamp"] =
                json!(UnixNanos::from((now + 60) * 1_000_000_000).to_rfc3339());
            "0.00000000"
        }
    };

    let reconciled = if matches!(timing, RowCountedTrade::DuringReadAfterTrade) && !filtered {
        FillState::new(
            OrderStatus::PartiallyFilled,
            dec!(1.0),
            dec!(0.4),
            &[RESTORED_TRADE_ID],
        )
    } else {
        FillState::new(OrderStatus::Accepted, dec!(1.0), dec!(0.0), &[])
    };

    *state.spot_open_orders_json.lock().await =
        Some(restored_order_rows_json("1.00000000", vol_exec, false, now));

    if !matches!(timing, RowCountedTrade::AfterMassStatus) {
        hold_response_for_message(
            &state,
            SPOT_OPEN_ORDERS_PATH,
            frame.to_string(),
            tap.once_filled(),
        )
        .await;
    }

    let mut manager = spot_manager(
        &harness,
        ExecutionManagerConfig {
            filtered_client_order_ids: filtered.then_some(client_order_id).into_iter().collect(),
            ..startup_manager_config(true, Some(60))
        },
    );

    let mass_status = spot_mass_status(&harness, Some(60)).await;
    manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
    assert_eq!(
        fill_state(&harness.cache().borrow(), &client_order_id),
        reconciled,
    );

    if matches!(timing, RowCountedTrade::AfterMassStatus) {
        state.ws_message_tx.send(frame.to_string()).unwrap();
    }

    let trade_id = TradeId::from(RESTORED_TRADE_ID);

    let traded = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.trade_ids().contains(&&trade_id))
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let filled = fill_state(&harness.cache().borrow(), &client_order_id);
    assert!(traded, "venue trade not applied: {filled:?}");
    assert_eq!(
        filled,
        FillState::new(
            OrderStatus::PartiallyFilled,
            dec!(1.0),
            dec!(0.4),
            &[RESTORED_TRADE_ID],
        ),
    );
}

/// The client restores only the open or in-flight orders it submitted itself on its account, with
/// a base quantity: a frame for any other cached order still reaches the engine as reports.
#[rstest]
#[case::quote_quantity(CachedSpotOrder::QuoteQuantity)]
#[case::other_client(CachedSpotOrder::OtherClient)]
#[case::other_account(CachedSpotOrder::OtherAccount)]
#[case::external(CachedSpotOrder::External)]
#[case::reconciled(CachedSpotOrder::Reconciled)]
#[case::closed(CachedSpotOrder::Closed)]
#[tokio::test]
async fn test_spot_unrestored_order_trade_frame_reaches_engine_as_reports(
    #[case] kind: CachedSpotOrder,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        kind,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    connect_restarted_spot_client(&harness, addr, false).await;

    state
        .ws_message_tx
        .send(restored_order_trade_frame(&instrument, None))
        .unwrap();
    let reported = harness
        .pump_until_routed(Duration::from_secs(3), RoutedKind::Report)
        .await;
    harness.pump_for(Duration::from_millis(300)).await;

    let routed: Vec<RoutedKind> = harness
        .routed()
        .iter()
        .copied()
        .filter(|kind| *kind != RoutedKind::Account)
        .collect();
    assert!(reported, "frame reached no report route: {routed:?}");
    assert_eq!(routed, [RoutedKind::Report, RoutedKind::Report]);
}

/// The client's first executions subscription asks Kraken for its open-orders snapshot exactly
/// when the client restored an order it tracks, and asks for no trade snapshot.
#[rstest]
#[case::accepted(Some(CachedSpotOrder::Accepted), true)]
#[case::in_flight(Some(CachedSpotOrder::InFlight), true)]
#[case::no_cached_order(None, false)]
#[case::quote_quantity(Some(CachedSpotOrder::QuoteQuantity), false)]
#[case::other_client(Some(CachedSpotOrder::OtherClient), false)]
#[case::other_account(Some(CachedSpotOrder::OtherAccount), false)]
#[case::external(Some(CachedSpotOrder::External), false)]
#[case::reconciled(Some(CachedSpotOrder::Reconciled), false)]
#[case::closed(Some(CachedSpotOrder::Closed), false)]
#[tokio::test]
async fn test_spot_connect_asks_for_the_open_orders_snapshot_exactly_when_it_restores_an_order(
    #[case] cached: Option<CachedSpotOrder>,
    #[case] snap_orders: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let harness = spot_harness(&instrument);

    if let Some(kind) = cached {
        add_cached_spot_order(
            harness.cache(),
            &instrument,
            kind,
            ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
        );
    }

    connect_restarted_spot_client(&harness, addr, false).await;
    wait_for_executions_subscriptions(&state, 1).await;

    let subscriptions = state.ws_execution_subscriptions.lock().unwrap().clone();
    assert_eq!(
        subscriptions
            .iter()
            .map(|params| (params["snap_orders"].clone(), params["snap_trades"].clone()))
            .collect::<Vec<_>>(),
        vec![(json!(snap_orders), json!(false))],
    );
}

/// The venue order ID of an open order the client did not restore.
const UNRESTORED_VENUE_ORDER_ID: &str = "OEXTRN-CCCCC-CCCCCC";

/// Kraken's open-orders snapshot of `UNRESTORED_VENUE_ORDER_ID`, a BUY limit of 0.5 at 25000.0 on
/// `instrument` echoing `cl_ord_id` when given one, then of the restored order resized to 2.0.
fn unrestored_and_restored_snapshot(instrument: &InstrumentAny, cl_ord_id: Option<&str>) -> String {
    let unrestored = captured_restored_order_frame(3, |exec| {
        exec["order_id"] = json!(UNRESTORED_VENUE_ORDER_ID);
        exec["symbol"] = json!(instrument.id().symbol.as_str());
        exec["side"] = json!("buy");
        exec["order_qty"] = json!(0.5);
        exec["limit_price"] = json!(25000.0);
        exec.as_object_mut().unwrap().remove("amended");
        if let Some(cl_ord_id) = cl_ord_id {
            exec["cl_ord_id"] = json!(cl_ord_id);
        }
    });

    let restored: Value =
        serde_json::from_str(&restored_order_snapshot_entry(instrument, 2.0, None)).unwrap();
    let mut snapshot: Value = serde_json::from_str(&unrestored).unwrap();
    snapshot["data"]
        .as_array_mut()
        .unwrap()
        .push(restored["data"][0].clone());
    snapshot.to_string()
}

/// An open order the client did not restore, which Kraken lists in the open-orders snapshot that
/// the client's first executions subscription asks for, stays with startup reconciliation: its
/// entry reaches the engine as no report and creates no order, while the restored order's entry
/// restates that order.
#[rstest]
#[tokio::test]
async fn test_spot_connect_snapshot_leaves_an_unrestored_open_order_to_reconciliation() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    *state.ws_executions_snapshot.lock().await =
        Some(unrestored_and_restored_snapshot(&instrument, None));
    let (handler, reports) = get_any_saving_handler::<OrderStatusReport>(None);
    let topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    msgbus::subscribe_any(topic.into(), handler.clone(), None);

    connect_restarted_spot_client(&harness, addr, false).await;

    let restated = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.quantity().as_decimal() == dec!(2.0))
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;
    msgbus::unsubscribe_any(topic.into(), &handler);

    let cache = harness.cache().borrow();
    assert_eq!(
        reports
            .get_messages()
            .iter()
            .map(|report| report.venue_order_id)
            .collect::<Vec<_>>(),
        [VenueOrderId::from(RESTORED_VENUE_ORDER_ID)],
    );
    assert!(
        cache
            .client_order_id(&VenueOrderId::from(UNRESTORED_VENUE_ORDER_ID))
            .is_none()
    );
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    let restored = fill_state(&cache, &client_order_id);
    assert!(restated, "restored order not restated: {restored:?}");
    assert_eq!(
        restored,
        FillState::new(OrderStatus::Accepted, dec!(2.0), dec!(0.0), &[]),
    );
}

/// What the entry of an open order the client did not restore echoes in an open-orders snapshot.
#[derive(Clone, Copy, Debug)]
enum UnrestoredEntry {
    /// No `cl_ord_id`, as for an order placed outside the node.
    External,
    /// The restored order's shortened `cl_ord_id`, as for a new order reusing it.
    EchoingRestoredClOrdId,
}

/// An open order the client did not restore keeps nothing from its entry in the open-orders
/// snapshot asked for at connect, whatever `cl_ord_id` the entry echoes, so its later frame without
/// `symbol` is dropped and left to reconciliation as on a subscription without the snapshot. A
/// reconnect's snapshot imports it as an external order.
#[rstest]
#[case::external(UnrestoredEntry::External, false)]
#[case::echoing_restored_cl_ord_id(UnrestoredEntry::EchoingRestoredClOrdId, false)]
#[case::external_after_reconnect(UnrestoredEntry::External, true)]
#[tokio::test]
async fn test_spot_unrestored_open_order_is_imported_only_from_a_reconnect_snapshot(
    #[case] entry: UnrestoredEntry,
    #[case] reconnect: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    let echoed = matches!(entry, UnrestoredEntry::EchoingRestoredClOrdId).then_some(&*cl_ord_id);
    *state.ws_executions_snapshot.lock().await =
        Some(unrestored_and_restored_snapshot(&instrument, echoed));
    let (handler, reports) = get_any_saving_handler::<OrderStatusReport>(None);
    let topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    msgbus::subscribe_any(topic.into(), handler.clone(), None);
    connect_restarted_spot_client(&harness, addr, false).await;

    let restated = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.quantity().as_decimal() == dec!(2.0))
        })
        .await;

    assert!(
        restated,
        "restored order not restated: {:?}",
        harness.routed()
    );
    let unrestored_venue_order_id = VenueOrderId::from(UNRESTORED_VENUE_ORDER_ID);
    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();

    let settled = if reconnect {
        state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
        wait_for_executions_subscriptions(&state, 2).await;
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.client_order_id(&unrestored_venue_order_id).is_some()
            })
            .await
    } else {
        // The restored order's reprice follows the unrestored order's sparse amend on the socket
        let sparse_amend = captured_restored_order_frame(2, |exec| {
            exec["order_id"] = json!(UNRESTORED_VENUE_ORDER_ID);
            exec["order_qty"] = json!(0.6);
            exec["limit_price"] = json!(25000.0);
        });

        let reprice = captured_restored_order_frame(2, |exec| {
            exec["limit_price"] = json!(26700.0);
            exec.as_object_mut().unwrap().remove("order_qty");
        });

        for frame in [sparse_amend, reprice] {
            state.ws_message_tx.send(frame).unwrap();
        }

        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|order| order.price() == Some(price))
            })
            .await
    };

    harness.pump_for(Duration::from_millis(300)).await;
    msgbus::unsubscribe_any(topic.into(), &handler);

    let cache = harness.cache().borrow();
    let reported: Vec<VenueOrderId> = reports
        .get_messages()
        .iter()
        .map(|report| report.venue_order_id)
        .collect();
    assert!(
        settled,
        "reported {reported:?}, routed {:?}",
        harness.routed()
    );

    if reconnect {
        assert!(
            reported.contains(&unrestored_venue_order_id),
            "{reported:?}"
        );
        let unrestored = cache
            .client_order_id(&unrestored_venue_order_id)
            .and_then(|id| cache.order(id))
            .unwrap();
        assert_eq!(
            (
                unrestored.strategy_id(),
                unrestored.status(),
                unrestored.quantity().as_decimal(),
            ),
            (
                StrategyId::from("EXTERNAL"),
                OrderStatus::Accepted,
                dec!(0.5)
            ),
        );
    } else {
        // The restored order's snapshot entry and its reprice, both during the startup read
        assert_eq!(reported, [VenueOrderId::from(RESTORED_VENUE_ORDER_ID); 2]);
        assert!(cache.client_order_id(&unrestored_venue_order_id).is_none());
        assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    }
}

/// An open order whose entry in the open-orders snapshot echoes a `cl_ord_id` that is not a valid
/// client order ID, which another tool on the account may send, names no order: at connect it stays
/// with startup reconciliation while the restored order's entry restates that order, and a
/// reconnect's snapshot imports it as an external order with no client order ID.
#[rstest]
#[case::empty_at_connect("", false)]
#[case::blank_at_connect("   ", false)]
#[case::non_ascii_at_connect("ordre-\u{e9}t\u{e9}", false)]
#[case::blank_after_reconnect("   ", true)]
#[case::non_ascii_after_reconnect("ordre-\u{e9}t\u{e9}", true)]
#[tokio::test]
async fn test_spot_snapshot_entry_echoing_an_invalid_cl_ord_id_names_no_order(
    #[case] cl_ord_id: &str,
    #[case] reconnect: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    *state.ws_executions_snapshot.lock().await = Some(unrestored_and_restored_snapshot(
        &instrument,
        Some(cl_ord_id),
    ));
    let (handler, reports) = get_any_saving_handler::<OrderStatusReport>(None);
    let topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    msgbus::subscribe_any(topic.into(), handler.clone(), None);
    let unrestored_venue_order_id = VenueOrderId::from(UNRESTORED_VENUE_ORDER_ID);

    connect_restarted_spot_client(&harness, addr, false).await;

    let restated = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.quantity().as_decimal() == dec!(2.0))
        })
        .await;

    if reconnect {
        state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
        wait_for_executions_subscriptions(&state, 2).await;
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.client_order_id(&unrestored_venue_order_id).is_some()
            })
            .await;
    }

    harness.pump_for(Duration::from_millis(300)).await;
    msgbus::unsubscribe_any(topic.into(), &handler);

    assert!(
        restated,
        "restored order not restated: {:?}",
        harness.routed()
    );
    let unrestored_reports: Vec<Option<ClientOrderId>> = reports
        .get_messages()
        .iter()
        .filter(|report| report.venue_order_id == unrestored_venue_order_id)
        .map(|report| report.client_order_id)
        .collect();
    let cache = harness.cache().borrow();

    if reconnect {
        assert!(!unrestored_reports.is_empty(), "{:?}", harness.routed());
        assert!(
            unrestored_reports.iter().all(Option::is_none),
            "{unrestored_reports:?}"
        );
        let unrestored = cache
            .client_order_id(&unrestored_venue_order_id)
            .and_then(|id| cache.order(id))
            .unwrap();
        assert_eq!(unrestored.strategy_id(), StrategyId::from("EXTERNAL"));
    } else {
        assert_eq!(unrestored_reports, []);
        assert!(cache.client_order_id(&unrestored_venue_order_id).is_none());
        assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    }
}

/// Kraken's documented `pending_new` frame, echoing `cl_ord_id`, then its `new` frame, for the
/// placement of `RESTORED_VENUE_ORDER_ID` on `instrument`.
fn restored_order_placement_frames(instrument: &InstrumentAny, cl_ord_id: &str) -> [String; 2] {
    let mut pending: Value = serde_json::from_str(&load_test_data(
        "ws_executions_pending_new_doc_example.json",
    ))
    .unwrap();
    let exec = &mut pending["data"][0];
    exec["order_id"] = json!(RESTORED_VENUE_ORDER_ID);
    exec["symbol"] = json!(instrument.id().symbol.as_str());
    exec["order_qty"] = json!(1.0);
    exec["limit_price"] = json!(26599.9);
    exec["cl_ord_id"] = json!(cl_ord_id);
    let new = json!({
        "channel": "executions",
        "type": "update",
        "data": [{
            "timestamp": "2023-09-22T10:33:05.709982Z",
            "order_status": "new",
            "exec_type": "new",
            "order_userref": 3,
            "order_id": RESTORED_VENUE_ORDER_ID,
        }],
        "sequence": 9,
    });
    [pending.to_string(), new.to_string()]
}

/// Caches `O-20260515-120000-001-001-1`, a Nautilus ID longer than Kraken's free-text limit, in
/// the state `kind` names, connects, and streams the placement frames echoing its shortened
/// `cl_ord_id`. Returns once the order leaves `SUBMITTED`, or the wait expires.
async fn accept_in_flight_order(kind: CachedSpotOrder) -> (ExecutionHarness, ClientOrderId) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    assert_ne!(cl_ord_id, client_order_id.as_str());
    add_cached_spot_order(harness.cache(), &instrument, kind, client_order_id);
    connect_restarted_spot_client(&harness, addr, false).await;

    for frame in restored_order_placement_frames(&instrument, &cl_ord_id) {
        state.ws_message_tx.send(frame).unwrap();
    }

    harness
        .pump_until(Duration::from_secs(3), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() != OrderStatus::Submitted)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;
    (harness, client_order_id)
}

/// The venue order ID the cached order's acceptance carries, and whether reconciliation applied it.
fn acceptance(order: &OrderAny) -> Option<(VenueOrderId, bool)> {
    order.events().iter().find_map(|event| match event {
        OrderEventAny::Accepted(accepted) => {
            Some((accepted.venue_order_id, accepted.reconciliation))
        }
        _ => None,
    })
}

/// An order submitted before a restart and not yet accepted is accepted through the order event
/// path when the stream echoes its shortened `cl_ord_id`.
#[rstest]
#[tokio::test]
async fn test_spot_restored_in_flight_order_accepts_from_echoed_cl_ord_id() {
    let (harness, client_order_id) = accept_in_flight_order(CachedSpotOrder::InFlight).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_order_status(&cache, &client_order_id, OrderStatus::Accepted);
    assert_eq!(
        acceptance(&cached),
        Some((VenueOrderId::from(RESTORED_VENUE_ORDER_ID), false)),
    );
    assert_tracked_used_events(harness.routed());
}

/// A quote-quantity order submitted before a restart stays on the report path, and its reports
/// name its full client order ID, so reconciliation applies them to the cached order.
#[rstest]
#[tokio::test]
async fn test_spot_in_flight_quote_quantity_order_reports_name_its_full_client_order_id() {
    let (harness, client_order_id) =
        accept_in_flight_order(CachedSpotOrder::QuoteQuantityInFlight).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_order_status(&cache, &client_order_id, OrderStatus::Accepted);
    assert_eq!(
        acceptance(&cached),
        Some((VenueOrderId::from(RESTORED_VENUE_ORDER_ID), true)),
    );
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert!(!harness.routed().contains(&RoutedKind::Order));
}

/// An order submitted before a restart and not yet accepted, whose fill the stream reports during
/// the client's startup read, is accepted before the fill applies.
#[rstest]
#[tokio::test]
async fn test_spot_restored_in_flight_order_fill_during_startup_read_accepts_it_first() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::InFlight,
        client_order_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;
    let frame = restored_order_trade_frame(&instrument, Some(&cl_ord_id));

    fill_restored_order(&mut harness, &state, frame, client_order_id).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        event_types(&cached),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::Filled,
        ],
    );
    assert_eq!(
        acceptance(&cached),
        Some((VenueOrderId::from(RESTORED_VENUE_ORDER_ID), false)),
    );
    assert_eq!(
        applied_fills(&cached),
        [(TradeId::from(RESTORED_TRADE_ID), true)],
    );
}

/// A restored order that Kraken grows from 1.0 to 2.0 while the client connects, and then fills for
/// 1.0, takes the resize before the fill and leaves 1.0 working. During the startup read both reach
/// the engine as reports, which a node connecting the client applies in stream order ahead of the
/// order events it holds back.
#[rstest]
#[tokio::test]
async fn test_spot_restored_order_resized_while_connecting_takes_the_resize_before_its_fill() {
    const TRADE_ID: &str = "TRSZCN-AAAAA-000001";
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;

    let resize = captured_restored_order_frame(2, |exec| {
        assert_eq!(exec["exec_type"], json!("amended"));
        exec["order_qty"] = json!(2.0);
        exec["limit_price"] = json!(26599.9);
        exec["cum_qty"] = json!(0.0);
    });

    for frame in [
        resize,
        restored_order_trade(&instrument, TRADE_ID, dec!(1.0), dec!(1.0)),
    ] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let traded = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let filled = fill_state(&harness.cache().borrow(), &client_order_id);
    assert!(traded, "trade not applied: {filled:?}");
    assert_eq!(
        filled,
        FillState::new(
            OrderStatus::PartiallyFilled,
            dec!(2.0),
            dec!(1.0),
            &[TRADE_ID],
        ),
    );
    assert!(
        !harness.routed().contains(&RoutedKind::Order),
        "routed {:?}",
        harness.routed(),
    );
}

/// A WebSocket amend acknowledgement for an order the client submitted before a restart updates
/// the order.
#[rstest]
#[tokio::test]
async fn test_spot_restored_order_ws_amend_ack_updates_order() {
    let (addr, _state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = order.client_order_id();
    connect_restarted_spot_client(&harness, addr, true).await;
    let quantity = Quantity::from_decimal_dp(dec!(0.8), instrument.size_precision()).unwrap();
    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();

    harness.modify_via_risk(&order, Some(price), Some(quantity));

    let updated = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() != OrderStatus::PendingUpdate)
        })
        .await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(updated, "amend left the order {:?}", cached.status());
    assert_order_status(&cache, &client_order_id, OrderStatus::Accepted);
    assert_eq!(cached.quantity(), quantity);
    assert_eq!(cached.price(), Some(price));
}

/// Kraken's captured executions frame at `index` in `ws_executions_order_snapshot.json`, naming
/// `RESTORED_VENUE_ORDER_ID` and edited by `edit`.
fn captured_restored_order_frame(index: usize, edit: impl FnOnce(&mut Value)) -> String {
    let mut messages: Vec<Value> =
        serde_json::from_str(&load_test_data("ws_executions_order_snapshot.json")).unwrap();
    let mut message = messages.swap_remove(index);
    let exec = &mut message["data"][0];
    exec["order_id"] = json!(RESTORED_VENUE_ORDER_ID);
    edit(exec);
    message.to_string()
}

/// A restored order closes on Kraken's captured `canceled` frame, which states no `symbol` or
/// `cl_ord_id`.
#[rstest]
#[tokio::test]
async fn test_spot_restored_order_takes_a_canceled_frame_without_symbol() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    connect_restarted_spot_client(&harness, addr, false).await;

    let frame = captured_restored_order_frame(4, |exec| {
        assert!(exec.get("symbol").is_none() && exec.get("cl_ord_id").is_none());
    });

    state.ws_message_tx.send(frame).unwrap();

    let closed = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&order.client_order_id())
                .is_some_and(|order| order.status() == OrderStatus::Canceled)
        })
        .await;

    assert!(
        closed,
        "the cancel reached no order: {:?}",
        harness.routed()
    );
}

/// A restored order amended over REST takes Kraken's captured `amended` frame, which states no
/// `symbol` or `cl_ord_id`. A resize takes the `order_qty` the frame states, and a reprice whose
/// frame states no `order_qty` keeps the order's quantity.
#[rstest]
#[case::resize_states_order_qty(Some(dec!(0.8)), dec!(0.8))]
#[case::reprice_states_no_order_qty(None, dec!(1.0))]
#[tokio::test]
async fn test_spot_restored_order_takes_its_amended_frame_without_symbol(
    #[case] new_quantity: Option<Decimal>,
    #[case] expected_quantity: Decimal,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = order.client_order_id();
    connect_restarted_spot_client(&harness, addr, false).await;
    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();

    let quantity = new_quantity
        .map(|qty| Quantity::from_decimal_dp(qty, instrument.size_precision()).unwrap());

    harness.modify_via_risk(&order, Some(price), quantity);
    wait_for_count(&state.modify_request_count, 1).await;

    let frame = captured_restored_order_frame(2, |exec| {
        assert!(exec.get("symbol").is_none() && exec.get("cl_ord_id").is_none());
        exec["limit_price"] = json!(26700.0);
        match new_quantity {
            Some(qty) => exec["order_qty"] = json!(qty.to_string().parse::<f64>().unwrap()),
            None => {
                exec.as_object_mut().unwrap().remove("order_qty");
            }
        }
    });

    state.ws_message_tx.send(frame).unwrap();

    let updated = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() != OrderStatus::PendingUpdate)
        })
        .await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(updated, "amend left the order {:?}", cached.status());
    assert_order_status(&cache, &client_order_id, OrderStatus::Accepted);
    assert_eq!(cached.quantity().as_decimal(), expected_quantity);
    assert_eq!(cached.price(), Some(price));
}

/// Caches `RESTORED_CLIENT_ORDER_ID`, a SELL stop-limit of 1.0 at 26500.0 triggering at 26550.0
/// on `instrument` that Kraken holds as `RESTORED_VENUE_ORDER_ID`, accepted and, when `triggered`,
/// triggered.
fn add_cached_stop_limit(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    triggered: bool,
) -> ClientOrderId {
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    let venue_order_id = VenueOrderId::from(RESTORED_VENUE_ORDER_ID);
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from_decimal_dp(dec!(1.0), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(26500.0), instrument.price_precision()).unwrap())
        .trigger_price(Price::from_decimal_dp(dec!(26550.0), instrument.price_precision()).unwrap())
        .build();
    let mut events = vec![
        TestOrderEventStubs::submitted(&order, test_account_id()),
        TestOrderEventStubs::accepted(&order, test_account_id(), venue_order_id),
    ];

    if triggered {
        events.push(OrderEventAny::Triggered(OrderTriggered::new(
            test_trader_id(),
            test_strategy_id(),
            instrument.id(),
            client_order_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(venue_order_id),
            Some(test_account_id()),
            None,
        )));
    }

    let mut cache = cache.borrow_mut();
    cache
        .add_order(order, None, Some(*KRAKEN_CLIENT_ID), false)
        .unwrap();

    for event in &events {
        cache.update_order(event).unwrap();
    }

    client_order_id
}

/// A reconnect's open-orders snapshot entry for `RESTORED_VENUE_ORDER_ID`, stating `order_status`,
/// `order_qty` and `limit_price`.
fn stop_limit_snapshot_entry(order_status: &str, order_qty: f64, limit_price: f64) -> String {
    json!({"channel": "executions", "type": "snapshot", "data": [{
        "order_id": RESTORED_VENUE_ORDER_ID,
        "exec_type": "new",
        "order_status": order_status,
        "order_qty": order_qty,
        "limit_price": limit_price,
        "timestamp": "2026-01-01T00:00:05.000000Z",
    }]})
    .to_string()
}

fn event_types(order: &OrderAny) -> Vec<OrderEventType> {
    order
        .events()
        .iter()
        .map(|event| event.event_type())
        .collect()
}

/// A restored stop-limit order takes one `OrderTriggered` when a reconnect's open-orders snapshot
/// restates it triggered, whether the cache holds it triggered or only accepted.
#[rstest]
#[case::cached_triggered(true)]
#[case::cached_accepted(false)]
#[tokio::test]
async fn test_spot_restored_stop_limit_takes_its_trigger_once(#[case] cached_triggered: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = add_cached_stop_limit(harness.cache(), &instrument, cached_triggered);
    connect_restarted_spot_client(&harness, addr, false).await;

    reconnect_with_snapshot(&state, stop_limit_snapshot_entry("triggered", 1.0, 26500.0)).await;
    harness.pump_for(Duration::from_millis(500)).await;

    let cache = harness.cache().borrow();
    assert_order_status(&cache, &client_order_id, OrderStatus::Triggered);
    assert_eq!(
        event_types(&cache.order(&client_order_id).unwrap()),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::Triggered,
        ],
    );
    assert!(
        !harness.routed().contains(&RoutedKind::Order),
        "routed {:?}",
        harness.routed(),
    );
}

/// A restored stop-limit the cache holds as triggered stays triggered when a reconnect's
/// open-orders snapshot restates its resting limit as `new`, resized while the stream was down: the
/// restatement reports the order triggered at its new quantity.
#[rstest]
#[tokio::test]
async fn test_spot_restored_triggered_stop_limit_takes_a_restatement_of_its_resting_limit() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = add_cached_stop_limit(harness.cache(), &instrument, true);
    connect_restarted_spot_client(&harness, addr, false).await;
    let (handler, reports) = get_any_saving_handler::<OrderStatusReport>(None);
    let topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    msgbus::subscribe_any(topic.into(), handler.clone(), None);

    reconnect_with_snapshot(&state, stop_limit_snapshot_entry("new", 2.0, 26500.0)).await;

    let resized = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.quantity().as_decimal() == dec!(2.0))
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;
    msgbus::unsubscribe_any(topic.into(), &handler);

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(resized, "restatement not applied: {:?}", cached.events());
    assert_order_status(&cache, &client_order_id, OrderStatus::Triggered);
    assert_eq!(
        event_types(&cached),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::Triggered,
            OrderEventType::Updated,
        ],
    );
    assert_eq!(
        reports
            .get_messages()
            .iter()
            .map(|report| (
                report.venue_order_id,
                report.order_status,
                report.quantity.as_decimal()
            ))
            .collect::<Vec<_>>(),
        [(
            VenueOrderId::from(RESTORED_VENUE_ORDER_ID),
            OrderStatus::Triggered,
            dec!(2.0),
        )],
    );
}

/// A restored trailing stop-limit keeps its limit and trigger when a reconnect's open-orders snapshot
/// restates it with a `limit_price`, which a trailing order's frame can state as an offset, and takes
/// the restated quantity.
#[rstest]
#[tokio::test]
async fn test_spot_restored_trailing_stop_limit_restatement_keeps_its_prices() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    let price = Price::from_decimal_dp(dec!(26500.0), instrument.price_precision()).unwrap();
    let trigger_price =
        Price::from_decimal_dp(dec!(26550.0), instrument.price_precision()).unwrap();
    let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from_decimal_dp(dec!(1.0), instrument.size_precision()).unwrap())
        .price(price)
        .trigger_price(trigger_price)
        .trigger_type(TriggerType::LastPrice)
        .limit_offset(dec!(50))
        .trailing_offset(dec!(50))
        .trailing_offset_type(TrailingOffsetType::Price)
        .build();

    {
        let mut cache = harness.cache().borrow_mut();
        cache
            .add_order(order.clone(), None, Some(*KRAKEN_CLIENT_ID), false)
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::submitted(&order, test_account_id()))
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::accepted(
                &order,
                test_account_id(),
                VenueOrderId::from(RESTORED_VENUE_ORDER_ID),
            ))
            .unwrap();
    }

    connect_restarted_spot_client(&harness, addr, false).await;

    reconnect_with_snapshot(&state, stop_limit_snapshot_entry("new", 2.0, 50.0)).await;

    let resized = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.quantity().as_decimal() == dec!(2.0))
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(resized, "restatement not applied: {:?}", cached.events());
    assert_eq!(
        (
            cached.status(),
            cached.quantity().as_decimal(),
            cached.price(),
            cached.trigger_price(),
        ),
        (
            OrderStatus::Accepted,
            dec!(2.0),
            Some(price),
            Some(trigger_price),
        ),
    );
}

/// A reconnect's restatement of a restored order states the fills the stream counted, so the engine
/// infers no fill from an entry whose `cum_qty` counts a trade the stream missed. That trade stays
/// with reconciliation under its venue trade ID.
#[rstest]
#[tokio::test]
async fn test_spot_restored_order_restatement_infers_no_fill_the_stream_missed() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    let cached_fill = restored_order_cached_fill(harness.cache(), &instrument, client_order_id);
    harness
        .cache()
        .borrow_mut()
        .update_order(&cached_fill)
        .unwrap();
    connect_restarted_spot_client(&harness, addr, false).await;

    let snapshot = captured_restored_order_frame(3, |exec| {
        exec["symbol"] = json!(instrument.id().symbol.as_str());
        exec["side"] = json!("sell");
        exec["order_qty"] = json!(2.0);
        exec["limit_price"] = json!(26599.9);
        exec["order_status"] = json!("partially_filled");
        exec["cum_qty"] = json!(0.7);
    });

    reconnect_with_snapshot(&state, snapshot).await;

    let resized = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.quantity().as_decimal() == dec!(2.0))
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(resized, "restatement not applied: {:?}", cached.events());
    assert_eq!(
        (
            cached.status(),
            cached.quantity().as_decimal(),
            cached.filled_qty().as_decimal(),
        ),
        (OrderStatus::PartiallyFilled, dec!(2.0), dec!(0.4)),
    );
    assert_eq!(
        cached.trade_ids(),
        [&TradeId::from(RESTORED_CACHED_TRADE_ID)]
    );
}

/// A reconnect's restatement of an order submitted in the session, after the client's startup read
/// and before the stream counts any fill of it, updates the order's terms alone, so the engine takes
/// the restated terms and infers no fill from an entry whose `cum_qty` counts a trade the stream
/// missed. That trade stays with reconciliation under its venue trade ID.
#[rstest]
fn test_spot_tracked_order_restatement_infers_no_fill_the_stream_missed() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let client_order_id = ClientOrderId::from("O-TRACKED-LIMIT");
    let quantity = Quantity::from("5.00000000");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(Price::from("0.4571"))
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, test_account_id());

    {
        let mut cache = harness.cache().borrow_mut();
        cache
            .add_order(order, None, Some(*KRAKEN_CLIENT_ID), false)
            .unwrap();
        cache.update_order(&submitted).unwrap();
    }

    let state = WsDispatchState::new();
    state.register_identity(
        client_order_id,
        OrderIdentity {
            strategy_id: test_strategy_id(),
            instrument_id: instrument.id(),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity,
        },
    );

    let captured = captured_snapshot_frames();

    let frames = [
        patched_spot_frame(&captured[0], json!({"cl_ord_id": "O-TRACKED-LIMIT"})),
        captured[1].clone(),
        patched_spot_frame(
            &captured[3],
            json!({"order_status": "partially_filled", "cum_qty": 2.0, "cum_cost": 0.9142}),
        ),
    ];

    let events = dispatch_spot_frames(&frames, &state, &instrument);
    let restatement = match events[2].as_slice() {
        [ExecutionEvent::Order(OrderEventAny::Updated(updated))] => {
            Some((updated.quantity, updated.price, updated.trigger_price))
        }
        _ => None,
    };

    replay_spot_events(&harness, events);

    let order = only_order(&harness);
    assert_eq!(
        (order.status(), order.quantity(), order.filled_qty()),
        (
            OrderStatus::Accepted,
            Quantity::from("6.00000000"),
            Quantity::from("0.00000000"),
        ),
    );
    assert_eq!(
        event_types(&order),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::Updated,
        ],
    );
    assert!(order.trade_ids().is_empty(), "{:?}", order.trade_ids());
    assert_eq!(
        restatement,
        Some((
            Quantity::from("6.00000000"),
            Some(Price::from("0.4571")),
            None
        )),
    );
}

/// Kraken's captured open-orders snapshot entry, restating `RESTORED_VENUE_ORDER_ID` on `instrument`
/// as a SELL limit of `order_qty` at 26599.9 and echoing `cl_ord_id` when given one.
fn restored_order_snapshot_entry(
    instrument: &InstrumentAny,
    order_qty: f64,
    cl_ord_id: Option<&str>,
) -> String {
    captured_restored_order_frame(3, |exec| {
        assert_eq!(exec["exec_type"], json!("new"));
        exec["symbol"] = json!(instrument.id().symbol.as_str());
        exec["side"] = json!("sell");
        exec["order_qty"] = json!(order_qty);
        exec["limit_price"] = json!(26599.9);
        if let Some(cl_ord_id) = cl_ord_id {
            exec["cl_ord_id"] = json!(cl_ord_id);
        }
    })
}

/// How an order that a reconnect's open-orders snapshot restates closes after its first trade.
#[derive(Clone, Copy, Debug)]
enum RestatedOrderClose {
    /// Its second trade and its `filled` frame complete it.
    Filled,
    /// Kraken resolves the cancel the order had pending across the reconnect with its `canceled`
    /// frame.
    CancelResolved,
    /// Kraken rejects the cancel the order had pending across the reconnect, answering it after the
    /// first trade.
    CancelRejected,
}

/// A working order takes the terms the reconnect's open-orders snapshot restates before its next
/// fill, whether the client restored the order or submitted it in this session: its first trade, of
/// half the restated quantity, leaves it working at the restated quantity and price, and its second
/// trade completes it there. A cancel pending across the reconnect stays pending through the
/// restatement, whether it states a larger quantity, a new price alone or unchanged terms, which
/// update nothing, and through the trade, until Kraken resolves the cancel or rejects it, which
/// leaves the order working at the restated quantity.
#[rstest]
#[case::filled(true, dec!(2.0), dec!(26599.9), RestatedOrderClose::Filled)]
#[case::cancel_resolved(true, dec!(2.0), dec!(26599.9), RestatedOrderClose::CancelResolved)]
#[case::cancel_rejected(true, dec!(2.0), dec!(26599.9), RestatedOrderClose::CancelRejected)]
#[case::submitted_cancel_resolved(
    false,
    dec!(2.0),
    dec!(26599.9),
    RestatedOrderClose::CancelResolved
)]
#[case::repriced_cancel_resolved(
    true,
    dec!(1.0),
    dec!(26700.0),
    RestatedOrderClose::CancelResolved
)]
#[case::unchanged_cancel_resolved(
    true,
    dec!(1.0),
    dec!(26599.9),
    RestatedOrderClose::CancelResolved
)]
#[case::submitted_unchanged_cancel_resolved(
    false,
    dec!(1.0),
    dec!(26599.9),
    RestatedOrderClose::CancelResolved
)]
#[tokio::test]
async fn test_spot_order_takes_its_reconnect_restatement_before_its_fills(
    #[case] restored: bool,
    #[case] restated_qty: Decimal,
    #[case] restated_price: Decimal,
    #[case] close: RestatedOrderClose,
) {
    const FIRST_TRADE_ID: &str = "TRSZ01-AAAAA-000001";
    const SECOND_TRADE_ID: &str = "TRSZ02-AAAAA-000002";
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);

    let client_order_id = ClientOrderId::from(if restored {
        RESTORED_CLIENT_ORDER_ID
    } else {
        "O-SESSION"
    });

    let order = if restored {
        let order = add_cached_spot_order(
            harness.cache(),
            &instrument,
            CachedSpotOrder::Accepted,
            client_order_id,
        );
        connect_restarted_spot_client(&harness, addr, false).await;
        order
    } else {
        connect_restarted_spot_client(&harness, addr, false).await;
        state.command_responses.lock().await.submit =
            OrderCommandResponse::Body(r#"{"error":[],"result":{"txid":["ORESTO-AAAAA-AAAAAA"]}}"#);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from_decimal_dp(dec!(1.0), instrument.size_precision()).unwrap())
            .price(Price::from_decimal_dp(dec!(26599.9), instrument.price_precision()).unwrap())
            .time_in_force(TimeInForce::Gtc)
            .build();
        harness.submit_via_risk(&order);
        wait_for_count(&state.submit_request_count, 1).await;
        for frame in restored_order_placement_frames(&instrument, client_order_id.as_str()) {
            state.ws_message_tx.send(frame).unwrap();
        }

        let accepted = harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|order| order.status() == OrderStatus::Accepted)
            })
            .await;

        assert!(accepted, "order not accepted: {:?}", harness.routed());
        order
    };

    wait_for_executions_subscriptions(&state, 1).await;
    let (release_cancel_response, cancel_response_released) = tokio::sync::oneshot::channel();

    match close {
        RestatedOrderClose::Filled => {
            state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
        }
        RestatedOrderClose::CancelResolved => {
            harness.cancel_via_execution(&order);
            wait_for_count(&state.cancel_request_count, 1).await;
            state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
        }
        RestatedOrderClose::CancelRejected => {
            state.command_responses.lock().await.single_cancel =
                SingleCancelResponse::Body(r#"{"error":["EOrder:Rate limit exceeded"]}"#);
            hold_response_for_message(
                &state,
                SPOT_CANCEL_ORDER_PATH,
                WS_DROP.to_string(),
                cancel_response_released,
            )
            .await;
            harness.cancel_via_execution(&order);
        }
    }

    wait_for_executions_subscriptions(&state, 2).await;

    let as_f64 = |value: Decimal| value.to_string().parse::<f64>().unwrap();

    let at_restated_price = |frame: String, last_qty: Decimal, cum_qty: Decimal| {
        let mut frame: Value = serde_json::from_str(&frame).unwrap();
        let exec = &mut frame["data"][0];
        exec["last_price"] = json!(as_f64(restated_price));
        exec["avg_price"] = json!(as_f64(restated_price));
        exec["cost"] = json!(as_f64(last_qty * restated_price));
        exec["cum_cost"] = json!(as_f64(cum_qty * restated_price));
        frame.to_string()
    };

    let mut snapshot: Value = serde_json::from_str(&restored_order_snapshot_entry(
        &instrument,
        as_f64(restated_qty),
        None,
    ))
    .unwrap();
    snapshot["data"][0]["limit_price"] = json!(as_f64(restated_price));
    let first_qty = restated_qty / dec!(2);
    let first_trade = at_restated_price(
        restored_order_trade(&instrument, FIRST_TRADE_ID, first_qty, first_qty),
        first_qty,
        first_qty,
    );

    for frame in [snapshot.to_string(), first_trade] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let traded = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.filled_qty().is_positive())
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let price = Price::from_decimal_dp(restated_price, instrument.price_precision()).unwrap();
    let cancel_pending = !matches!(close, RestatedOrderClose::Filled);

    let after_pending_cancel = |order: &OrderAny| -> Vec<OrderEventType> {
        event_types(order)
            .into_iter()
            .skip_while(|event_type| *event_type != OrderEventType::PendingCancel)
            .skip(1)
            .collect()
    };

    let mut restated_events = Vec::new();
    if restated_qty != dec!(1.0) || restated_price != dec!(26599.9) {
        restated_events.push(OrderEventType::Updated);
    }

    restated_events.push(OrderEventType::Filled);

    {
        let cache = harness.cache().borrow();
        let after_first_trade = fill_state(&cache, &client_order_id);
        let cached = cache.order(&client_order_id).unwrap();
        assert!(traded, "first trade not applied: {after_first_trade:?}");
        assert_eq!(
            (after_first_trade, cached.price()),
            (
                FillState::new(
                    if cancel_pending {
                        OrderStatus::PendingCancel
                    } else {
                        OrderStatus::PartiallyFilled
                    },
                    restated_qty,
                    first_qty,
                    &[FIRST_TRADE_ID],
                ),
                Some(price),
            ),
        );

        if cancel_pending {
            assert_eq!(after_pending_cancel(&cached), restated_events);
        }
    }

    let expected = match close {
        RestatedOrderClose::Filled => {
            for frame in [
                at_restated_price(
                    restored_order_trade(
                        &instrument,
                        SECOND_TRADE_ID,
                        restated_qty - first_qty,
                        restated_qty,
                    ),
                    restated_qty - first_qty,
                    restated_qty,
                ),
                restored_order_filled_frame(restated_qty),
            ] {
                state.ws_message_tx.send(frame).unwrap();
            }

            FillState::new(
                OrderStatus::Filled,
                restated_qty,
                restated_qty,
                &[FIRST_TRADE_ID, SECOND_TRADE_ID],
            )
        }
        RestatedOrderClose::CancelResolved => {
            let canceled = captured_restored_order_frame(4, |exec| {
                exec["cum_qty"] = json!(as_f64(first_qty));
                exec["cum_cost"] = json!(as_f64(first_qty * restated_price));
                exec["avg_price"] = json!(as_f64(restated_price));
            });

            state.ws_message_tx.send(canceled).unwrap();
            restated_events.push(OrderEventType::Canceled);

            FillState::new(
                OrderStatus::Canceled,
                restated_qty,
                first_qty,
                &[FIRST_TRADE_ID],
            )
        }
        RestatedOrderClose::CancelRejected => {
            release_cancel_response
                .send(())
                .expect("the cancel response was not held until the first trade");
            restated_events.push(OrderEventType::CancelRejected);

            FillState::new(
                OrderStatus::PartiallyFilled,
                restated_qty,
                first_qty,
                &[FIRST_TRADE_ID],
            )
        }
    };

    let settled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            fill_state(cache, &client_order_id) == expected
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let completed = fill_state(&cache, &client_order_id);
    let cached = cache.order(&client_order_id).unwrap();
    assert!(settled, "order left at {completed:?}");
    assert_eq!((completed, cached.price()), (expected, Some(price)));

    if cancel_pending {
        assert_eq!(after_pending_cancel(&cached), restated_events);
    }
}

/// A restored order with a reprice in flight across a reconnect keeps its pending update through a
/// reconnect's open-orders snapshot that states the terms the engine holds, and takes the reprice
/// from its `amended` frame. A snapshot that states the new price, whose `amended` frame the
/// disconnect lost, applies it.
#[rstest]
#[case::snapshot_before_the_reprice(false)]
#[case::snapshot_after_the_reprice(true)]
#[tokio::test]
async fn test_spot_restored_order_pending_update_takes_a_reconnect_snapshot(
    #[case] repriced: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = order.client_order_id();
    connect_restarted_spot_client(&harness, addr, false).await;
    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();
    harness.modify_via_risk(&order, Some(price), None);
    wait_for_count(&state.modify_request_count, 1).await;

    let pending = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() == OrderStatus::PendingUpdate)
        })
        .await;

    assert!(pending, "modify not pending: {:?}", harness.routed());
    let mut snapshot: Value =
        serde_json::from_str(&restored_order_snapshot_entry(&instrument, 1.0, None)).unwrap();

    if repriced {
        snapshot["data"][0]["limit_price"] = json!(26700.0);
    }

    reconnect_with_snapshot(&state, snapshot.to_string()).await;

    if !repriced {
        harness.pump_for(Duration::from_millis(300)).await;
        assert_order_status(
            &harness.cache().borrow(),
            &client_order_id,
            OrderStatus::PendingUpdate,
        );

        let amended = captured_restored_order_frame(2, |exec| {
            exec["limit_price"] = json!(26700.0);
            exec.as_object_mut().unwrap().remove("order_qty");
        });

        state.ws_message_tx.send(amended).unwrap();
    }

    let updated = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() != OrderStatus::PendingUpdate)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(updated, "modify left the order {:?}", cached.events());
    assert_eq!(
        (
            cached.status(),
            cached.quantity().as_decimal(),
            cached.price()
        ),
        (OrderStatus::Accepted, dec!(1.0), Some(price)),
    );
    assert_eq!(
        event_types(&cached),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::PendingUpdate,
            OrderEventType::Updated,
        ],
    );
}

/// A restored order that Kraken resized and repriced on the client's modify takes no second update
/// from a reconnect's open-orders snapshot stating the modified terms, whether the modify was
/// confirmed by its WebSocket acknowledgement or by its `amended` frame.
#[rstest]
#[case::ws_acknowledgement(true)]
#[case::amended_frame(false)]
#[tokio::test]
async fn test_spot_restored_order_modify_then_reconnect_snapshot_updates_it_once(
    #[case] use_ws_trade: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let order = add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let client_order_id = order.client_order_id();
    connect_restarted_spot_client(&harness, addr, use_ws_trade).await;
    let quantity = Quantity::from_decimal_dp(dec!(0.8), instrument.size_precision()).unwrap();
    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();

    harness.modify_via_risk(&order, Some(price), Some(quantity));

    if !use_ws_trade {
        wait_for_count(&state.modify_request_count, 1).await;

        let amended = captured_restored_order_frame(2, |exec| {
            exec["order_qty"] = json!(0.8);
            exec["limit_price"] = json!(26700.0);
        });

        state.ws_message_tx.send(amended).unwrap();
    }

    let modified = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() == OrderStatus::Accepted)
        })
        .await;

    assert!(modified, "modify not applied: {:?}", harness.routed());
    let mut snapshot: Value =
        serde_json::from_str(&restored_order_snapshot_entry(&instrument, 0.8, None)).unwrap();
    snapshot["data"][0]["limit_price"] = json!(26700.0);
    reconnect_with_snapshot(&state, snapshot.to_string()).await;
    let mut trade: Value =
        serde_json::from_str(&restored_order_trade_frame(&instrument, None)).unwrap();
    let exec = &mut trade["data"][0];
    exec["last_price"] = json!(26700.0);
    exec["avg_price"] = json!(26700.0);
    exec["cost"] = json!(10680.0);
    exec["cum_cost"] = json!(10680.0);

    fill_restored_order(&mut harness, &state, trade.to_string(), client_order_id).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        (
            cached.status(),
            cached.quantity(),
            cached.price(),
            cached.filled_qty().as_decimal(),
        ),
        (
            OrderStatus::PartiallyFilled,
            quantity,
            Some(price),
            dec!(0.4)
        ),
    );
    assert_eq!(
        event_types(&cached),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
            OrderEventType::PendingUpdate,
            OrderEventType::Updated,
            OrderEventType::Filled,
        ],
    );
}

/// What last moved a restored order's quantity before a sparse amend echoes its `cl_ord_id`.
#[derive(Clone, Copy, Debug)]
enum QuantityChange {
    /// A REST resize's `amended` frame, which states no `cl_ord_id`, after a reconnect's snapshot
    /// stated the order unchanged with its `cl_ord_id`.
    Resize,
    /// A reconnect's snapshot restating the order resized, with its `cl_ord_id`.
    Snapshot,
}

/// A sparse `amended` frame that echoes a restored order's shortened `cl_ord_id` and states no
/// `order_qty` keeps the latest quantity Kraken confirmed, whether a resize or a reconnect's
/// snapshot confirmed it.
#[rstest]
#[case::resize(QuantityChange::Resize)]
#[case::snapshot(QuantityChange::Snapshot)]
#[tokio::test]
async fn test_spot_restored_order_sparse_amend_echoing_its_cl_ord_id_keeps_its_latest_quantity(
    #[case] change: QuantityChange,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    assert_ne!(cl_ord_id, client_order_id.as_str());
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;

    let (snapshot_qty, mut frames) = match change {
        QuantityChange::Resize => (
            1.0,
            vec![captured_restored_order_frame(2, |exec| {
                assert!(exec.get("cl_ord_id").is_none());
                exec["order_qty"] = json!(2.0);
                exec["limit_price"] = json!(26599.9);
            })],
        ),
        QuantityChange::Snapshot => (2.0, Vec::new()),
    };

    reconnect_with_snapshot(
        &state,
        restored_order_snapshot_entry(&instrument, snapshot_qty, Some(&cl_ord_id)),
    )
    .await;
    frames.push(captured_restored_order_frame(2, |exec| {
        exec["cl_ord_id"] = json!(cl_ord_id);
        exec["limit_price"] = json!(26700.0);
        exec.as_object_mut().unwrap().remove("order_qty");
    }));

    let price = Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap();

    for frame in frames {
        state.ws_message_tx.send(frame).unwrap();
    }

    let repriced = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.price() == Some(price))
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert!(repriced, "sparse amend not applied: {:?}", cached.events());
    assert_eq!(
        (
            cached.status(),
            cached.quantity().as_decimal(),
            cached.price()
        ),
        (OrderStatus::Accepted, dec!(2.0), Some(price)),
    );
}

/// A restored order's frame that echoes its shortened `cl_ord_id` applies to the restored order after
/// an order submitted in the session reuses that shortened ID: the frame's venue order ID resolves it
/// first.
#[rstest]
#[tokio::test]
async fn test_spot_restored_order_frame_resolves_by_venue_order_id_before_a_reused_cl_ord_id() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let restored_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let reusing_id = ClientOrderId::from("O-20260516-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&restored_id);
    assert_eq!(truncate_cl_ord_id(&reusing_id), cl_ord_id);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        restored_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;
    let reusing = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(reusing_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from_decimal_dp(dec!(0.1), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(26000.0), instrument.price_precision()).unwrap())
        .build();
    harness.submit_via_risk(&reusing);
    wait_for_count(&state.submit_request_count, 1).await;
    let frame = restored_order_trade_frame(&instrument, Some(&cl_ord_id));

    fill_restored_order(&mut harness, &state, frame, restored_id).await;

    let cache = harness.cache().borrow();
    let restored = cache.order(&restored_id).unwrap();
    assert_eq!(
        (restored.status(), restored.filled_qty().as_decimal()),
        (OrderStatus::PartiallyFilled, dec!(0.4)),
    );
    assert_eq!(restored.trade_ids(), [&TradeId::from(RESTORED_TRADE_ID)]);
    assert_filled_qty(&cache, &reusing_id, dec!(0));
}

/// The venue order that reuses a restored order's `cl_ord_id`.
const REUSING_VENUE_ORDER_ID: &str = "ONEWVO-BBBBB-BBBBBB";

/// The executions frames of `REUSING_VENUE_ORDER_ID`, a SELL limit of 0.8 at 26700.0 on
/// `instrument` echoing `cl_ord_id`: its entry in a reconnect's open-orders snapshot, its 0.4 trade,
/// and Kraken's captured `canceled` frame, which states no `symbol` or `cl_ord_id`.
fn reusing_order_frames(instrument: &InstrumentAny, cl_ord_id: &str) -> [String; 3] {
    let snapshot = captured_restored_order_frame(3, |exec| {
        exec["order_id"] = json!(REUSING_VENUE_ORDER_ID);
        exec["symbol"] = json!(instrument.id().symbol.as_str());
        exec["side"] = json!("sell");
        exec["order_qty"] = json!(0.8);
        exec["limit_price"] = json!(26700.0);
        exec["cl_ord_id"] = json!(cl_ord_id);
    });

    let mut trade: Value =
        serde_json::from_str(&restored_order_trade_frame(instrument, Some(cl_ord_id))).unwrap();
    let exec = &mut trade["data"][0];
    exec["order_id"] = json!(REUSING_VENUE_ORDER_ID);
    exec["last_price"] = json!(26700.0);
    exec["avg_price"] = json!(26700.0);
    exec["cost"] = json!(10680.0);
    exec["cum_cost"] = json!(10680.0);

    let canceled = captured_restored_order_frame(4, |exec| {
        exec["order_id"] = json!(REUSING_VENUE_ORDER_ID);
    });

    [snapshot, trade.to_string(), canceled]
}

/// The startup read when the reusing order was placed while the node was down: Kraken holds it
/// open, with the restored order canceled. Returns the `OpenOrders` and `ClosedOrders` results.
fn reused_cl_ord_id_rows_json(now: u64) -> (String, String) {
    let fixture: Value = serde_json::from_str(&load_test_data("http_open_orders.json")).unwrap();
    let row = |vol: &str, price: &str| {
        let mut row = fixture["result"]["open"]["O26VBY-ISGAE-JP5TLU"].clone();
        row["descr"]["type"] = json!("sell");
        row["descr"]["price"] = json!(price);
        row["descr"]["order"] = json!(format!("sell {vol} XBTUSDT @ limit {price}"));
        row["vol"] = json!(vol);
        row["price"] = json!("0.0");
        row["opentm"] = json!(now - 3_000);
        row
    };

    let open = row("0.80000000", "26700.0");
    let mut canceled = row("1.00000000", "26599.9");
    canceled["status"] = json!("canceled");
    canceled["closetm"] = json!(now - 60);

    (
        json!({ "error": [], "result": { "open": { REUSING_VENUE_ORDER_ID: open } } }).to_string(),
        json!({
            "error": [],
            "result": { "closed": { RESTORED_VENUE_ORDER_ID: canceled }, "count": 1 }
        })
        .to_string(),
    )
}

/// A new venue order whose frames echo the `cl_ord_id` of an order restored at another venue order
/// ID keeps its own venue order ID: its frames reach the engine as reports without the client
/// order ID, so they apply to the order holding that venue order ID and leave the restored order
/// alone. That holds for a shortened, an unshortened and a quote-quantity order's ID, whether the
/// startup read imported the new order or it is first seen on the stream.
#[rstest]
#[case::shortened_new("O-20260515-120000-001-001-1", CachedSpotOrder::Accepted, false)]
#[case::shortened_imported("O-20260515-120000-001-001-1", CachedSpotOrder::Accepted, true)]
#[case::unshortened_new(RESTORED_CLIENT_ORDER_ID, CachedSpotOrder::Accepted, false)]
#[case::unshortened_imported(RESTORED_CLIENT_ORDER_ID, CachedSpotOrder::Accepted, true)]
#[case::quote_quantity_new("O-20260515-120000-001-001-1", CachedSpotOrder::QuoteQuantity, false)]
#[case::quote_quantity_imported(
    "O-20260515-120000-001-001-1",
    CachedSpotOrder::QuoteQuantity,
    true
)]
#[tokio::test]
async fn test_spot_new_order_reusing_a_restored_cl_ord_id_keeps_its_venue_order_id(
    #[case] client_order_id: &str,
    #[case] kind: CachedSpotOrder,
    #[case] imported: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(client_order_id);
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    add_cached_spot_order(harness.cache(), &instrument, kind, client_order_id);
    let [snapshot, trade, canceled] = reusing_order_frames(&instrument, &cl_ord_id);

    // Kraken lists an order it held open at connect in the open-orders snapshot asked for then
    if imported {
        *state.ws_executions_snapshot.lock().await = Some(snapshot.clone());
    }

    connect_restarted_spot_client(&harness, addr, false).await;

    if imported {
        let (open_rows, closed_rows) = reused_cl_ord_id_rows_json(now_secs());
        *state.spot_open_orders_json.lock().await = Some(open_rows);
        *state.closed_orders_json.lock().await = Some(closed_rows);
        let mut manager = claiming_manager(&harness, false, true, Some(60));
        let mass_status = spot_mass_status(&harness, Some(60)).await;
        manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());
        assert!(
            harness
                .cache()
                .borrow()
                .client_order_id(&VenueOrderId::from(REUSING_VENUE_ORDER_ID))
                .is_some(),
            "startup reconciliation did not import the reusing order",
        );
    }

    reconnect_with_snapshot(&state, snapshot).await;
    for frame in [trade, canceled] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let reusing_order = |cache: &Cache| {
        cache
            .client_order_id(&VenueOrderId::from(REUSING_VENUE_ORDER_ID))
            .and_then(|id| cache.order(id))
            .map(|order| order.clone())
    };

    let canceled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            reusing_order(cache).is_some_and(|order| order.status() == OrderStatus::Canceled)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let restored = cache.order(&client_order_id).unwrap();
    let mut restored_events = vec![
        OrderEventType::Initialized,
        OrderEventType::Submitted,
        OrderEventType::Accepted,
    ];

    if imported {
        restored_events.push(OrderEventType::Canceled);
    }

    assert!(canceled, "routed {:?}", harness.routed());
    assert_eq!(
        (
            event_types(&restored),
            restored.filled_qty().as_decimal(),
            restored.venue_order_id(),
        ),
        (
            restored_events,
            dec!(0),
            Some(VenueOrderId::from(RESTORED_VENUE_ORDER_ID)),
        ),
    );
    let reusing = reusing_order(&cache).unwrap();
    assert_eq!(
        (
            reusing.client_order_id(),
            reusing.status(),
            reusing.quantity().as_decimal(),
            reusing.filled_qty().as_decimal(),
            reusing.price(),
        ),
        (
            ClientOrderId::from(REUSING_VENUE_ORDER_ID),
            OrderStatus::Canceled,
            dec!(0.8),
            dec!(0.4),
            Some(Price::from_decimal_dp(dec!(26700.0), instrument.price_precision()).unwrap()),
        ),
    );
    assert_eq!(reusing.trade_ids(), [&TradeId::from(RESTORED_TRADE_ID)]);
    assert!(
        harness
            .routed()
            .iter()
            .all(|kind| matches!(kind, RoutedKind::Report | RoutedKind::Account)),
        "routed {:?}",
        harness.routed(),
    );
}

/// A new venue order whose frames echo the `cl_ord_id` of an order filled in the session takes its
/// own fill under its own venue order ID, and leaves the filled order alone.
#[rstest]
#[tokio::test]
async fn test_spot_new_order_reusing_a_filled_cl_ord_id_takes_its_own_fill() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    connect_restarted_spot_client(&harness, addr, false).await;
    state.command_responses.lock().await.submit =
        OrderCommandResponse::Body(r#"{"error":[],"result":{"txid":["ORESTO-AAAAA-AAAAAA"]}}"#);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from_decimal_dp(dec!(0.1), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(26599.9), instrument.price_precision()).unwrap())
        .time_in_force(TimeInForce::Gtc)
        .build();
    harness.submit_via_risk(&order);
    wait_for_count(&state.submit_request_count, 1).await;
    let mut trade: Value =
        serde_json::from_str(&restored_order_trade_frame(&instrument, Some(&cl_ord_id))).unwrap();
    let exec = &mut trade["data"][0];
    exec["exec_id"] = json!("TFIRST-FILLX-AAAAAA");
    exec["side"] = json!("buy");
    exec["last_qty"] = json!(0.1);
    exec["cum_qty"] = json!(0.1);
    exec["cost"] = json!(2659.99);
    exec["cum_cost"] = json!(2659.99);

    let filled = captured_restored_order_frame(4, |exec| {
        exec["order_status"] = json!("filled");
        exec["exec_type"] = json!("filled");
        exec["cum_qty"] = json!(0.1);
    });

    for frame in [trade.to_string(), filled] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let closed = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() == OrderStatus::Filled)
        })
        .await;

    assert!(closed, "routed {:?}", harness.routed());
    let filled_events = event_types(&harness.cache().borrow().order(&client_order_id).unwrap());
    let [snapshot, trade, canceled] = reusing_order_frames(&instrument, &cl_ord_id);

    reconnect_with_snapshot(&state, snapshot).await;
    for frame in [trade, canceled] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let reusing_id = ClientOrderId::from(REUSING_VENUE_ORDER_ID);

    let canceled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&reusing_id)
                .is_some_and(|order| order.status() == OrderStatus::Canceled)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    assert!(canceled, "routed {:?}", harness.routed());
    let first = cache.order(&client_order_id).unwrap();
    assert_eq!(
        (event_types(&first), first.venue_order_id()),
        (
            filled_events,
            Some(VenueOrderId::from(RESTORED_VENUE_ORDER_ID)),
        ),
    );
    let reusing = cache.order(&reusing_id).unwrap();
    assert_eq!(
        (
            reusing.venue_order_id(),
            reusing.quantity().as_decimal(),
            reusing.filled_qty().as_decimal(),
        ),
        (
            Some(VenueOrderId::from(REUSING_VENUE_ORDER_ID)),
            dec!(0.8),
            dec!(0.4),
        ),
    );
    assert_eq!(reusing.trade_ids(), [&TradeId::from(RESTORED_TRADE_ID)]);
}

/// A new venue order whose frames echo the `cl_ord_id` of a submission Kraken rejected takes its own
/// fill under its own venue order ID, and leaves the rejected order alone.
#[rstest]
#[tokio::test]
async fn test_spot_new_order_reusing_a_rejected_cl_ord_id_takes_its_own_fill() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);
    connect_restarted_spot_client(&harness, addr, false).await;
    state.command_responses.lock().await.submit = OrderCommandResponse::StructuredReject;
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from_decimal_dp(dec!(0.1), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(26599.9), instrument.price_precision()).unwrap())
        .time_in_force(TimeInForce::Gtc)
        .build();
    harness.submit_via_risk(&order);

    let rejected = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&client_order_id)
                .is_some_and(|order| order.status() == OrderStatus::Rejected)
        })
        .await;

    assert!(rejected, "routed {:?}", harness.routed());
    let [snapshot, trade, canceled] = reusing_order_frames(&instrument, &cl_ord_id);

    reconnect_with_snapshot(&state, snapshot).await;
    for frame in [trade, canceled] {
        state.ws_message_tx.send(frame).unwrap();
    }

    let reusing_id = ClientOrderId::from(REUSING_VENUE_ORDER_ID);

    let canceled = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&reusing_id)
                .is_some_and(|order| order.status() == OrderStatus::Canceled)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    assert!(canceled, "routed {:?}", harness.routed());
    let first = cache.order(&client_order_id).unwrap();
    assert_eq!(
        (
            first.status(),
            first.venue_order_id(),
            first.filled_qty().as_decimal(),
        ),
        (OrderStatus::Rejected, None, dec!(0)),
    );
    let reusing = cache.order(&reusing_id).unwrap();
    assert_eq!(
        (
            reusing.venue_order_id(),
            reusing.quantity().as_decimal(),
            reusing.filled_qty().as_decimal(),
        ),
        (
            Some(VenueOrderId::from(REUSING_VENUE_ORDER_ID)),
            dec!(0.8),
            dec!(0.4),
        ),
    );
    assert_eq!(reusing.trade_ids(), [&TradeId::from(RESTORED_TRADE_ID)]);
}

/// A quote-quantity order restored with its venue order ID leaves a newer order alone when Kraken
/// replays its `canceled` frame, echoing the `cl_ord_id` both IDs shorten to, while the newer order
/// awaits its REST reply: the newer order takes only its own frames.
#[rstest]
#[tokio::test]
async fn test_spot_restored_quote_quantity_orders_replayed_cancel_leaves_a_newer_order_alone() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let restored_id = ClientOrderId::from("O-20260514-120000-001-001-1");
    let newer_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&newer_id);
    assert_eq!(truncate_cl_ord_id(&restored_id), cl_ord_id);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::QuoteQuantity,
        restored_id,
    );
    connect_restarted_spot_client(&harness, addr, false).await;

    let canceled = |cl_ord_id: Option<&str>| {
        captured_restored_order_frame(4, |exec| {
            exec["symbol"] = json!(instrument.id().symbol.as_str());
            if let Some(cl_ord_id) = cl_ord_id {
                exec["cl_ord_id"] = json!(cl_ord_id);
            }
        })
    };

    state.ws_message_tx.send(canceled(None)).unwrap();

    let closed = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&restored_id)
                .is_some_and(|order| order.status() == OrderStatus::Canceled)
        })
        .await;

    assert!(closed, "routed {:?}", harness.routed());
    let (release, released) = tokio::sync::oneshot::channel();
    hold_response_for_message(
        &state,
        "/0/private/AddOrder",
        canceled(Some(&cl_ord_id)),
        released,
    )
    .await;
    state.command_responses.lock().await.submit =
        OrderCommandResponse::Body(r#"{"error":[],"result":{"txid":["ONEWVO-BBBBB-BBBBBB"]}}"#);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(newer_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from_decimal_dp(dec!(0.1), instrument.size_precision()).unwrap())
        .price(Price::from_decimal_dp(dec!(26599.9), instrument.price_precision()).unwrap())
        .time_in_force(TimeInForce::Gtc)
        .build();

    harness.submit_via_risk(&order);
    // The server pushes the replayed cancel once the submit request arrives and holds its reply
    wait_until_async(
        || async {
            !state
                .ws_message_before_response
                .lock()
                .await
                .contains_key("/0/private/AddOrder")
        },
        Duration::from_secs(5),
    )
    .await;

    harness.pump_for(Duration::from_millis(300)).await;
    release.send(()).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;

    for frame in restored_order_placement_frames(&instrument, &cl_ord_id) {
        let mut frame: Value = serde_json::from_str(&frame).unwrap();
        let exec = &mut frame["data"][0];
        exec["order_id"] = json!(REUSING_VENUE_ORDER_ID);
        if exec.get("order_qty").is_some() {
            exec["order_qty"] = json!(0.1);
            exec["side"] = json!("buy");
        }

        state.ws_message_tx.send(frame.to_string()).unwrap();
    }

    let accepted = harness
        .pump_until(Duration::from_secs(5), |cache| {
            cache
                .order(&newer_id)
                .is_some_and(|order| order.status() == OrderStatus::Accepted)
        })
        .await;

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    assert!(accepted, "routed {:?}", harness.routed());
    let newer = cache.order(&newer_id).unwrap();
    assert_eq!(
        (event_types(&newer), newer.venue_order_id()),
        (
            vec![
                OrderEventType::Initialized,
                OrderEventType::Submitted,
                OrderEventType::Accepted,
            ],
            Some(VenueOrderId::from(REUSING_VENUE_ORDER_ID)),
        ),
    );
    assert_order_status(&cache, &restored_id, OrderStatus::Canceled);
}

#[rstest]
#[tokio::test]
async fn test_spot_startup_close_of_restored_quote_order_suppresses_late_status() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let harness = spot_harness(&instrument);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::QuoteQuantity,
        ClientOrderId::from(RESTORED_CLIENT_ORDER_ID),
    );
    let tap = connect_tapped(connect_restarted_spot_client(&harness, addr, false)).await;
    let mut rows: Value =
        serde_json::from_str(&restored_order_rows_json("1.0", "0", true, now_secs())).unwrap();
    rows["result"]["closed"][RESTORED_VENUE_ORDER_ID]["status"] = json!("canceled");
    *state.closed_orders_json.lock().await = Some(rows.to_string());
    let mass_status = spot_mass_status(&harness, Some(60)).await;
    assert_eq!(
        mass_status
            .order_reports()
            .get(&VenueOrderId::new(RESTORED_VENUE_ORDER_ID))
            .unwrap()
            .order_status,
        OrderStatus::Canceled,
    );

    let mut late = tap.once(|event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report))
            if report.venue_order_id.as_str() == RESTORED_VENUE_ORDER_ID)
    });

    let sentinel = tap.once(|event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(report))
            if report.venue_order_id.as_str() == RESTORED_VENUE_ORDER_ID)
    });

    let cancel = captured_restored_order_frame(4, |exec| {
        exec["symbol"] = json!(instrument.id().symbol.as_str());
    });

    state.ws_message_tx.send(cancel).unwrap();
    state
        .ws_message_tx
        .send(restored_order_trade_frame(&instrument, None))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), sentinel)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        late.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

/// A quote-quantity order this client submits under the shortened `cl_ord_id` of its closed order
/// reports under its client order ID and at its own quantity, although dispatch does not track it
/// and the closed order's late frames state the closed order's quantity.
#[rstest]
#[tokio::test]
async fn test_spot_quote_quantity_order_reusing_a_closed_orders_id_reports_under_it(
    #[values("canceled", "filled")] close: &str,
    #[values(false, true)] earlier_is_quote_quantity: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::from("O-20260515-120000-001-001-1");
    let cl_ord_id = truncate_cl_ord_id(&client_order_id);

    let cached_order = |is_quote_quantity: bool| {
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(btcusdt_spot_instrument().id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .quote_quantity(is_quote_quantity)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, true)
            .unwrap();
        order
    };

    // A quote-quantity order's frames omit its base quantity
    let order_qty = (!earlier_is_quote_quantity).then_some(10.0);

    let frame = |order_id: &str, exec_type: &str, order_status: &str, filled: f64| {
        external_btc_frame(json!({
            "order_id": order_id,
            "order_qty": if order_id == RESTORED_VENUE_ORDER_ID { order_qty } else { None },
            "cl_ord_id": cl_ord_id,
            "exec_type": exec_type,
            "order_status": order_status,
            "order_type": "market",
            "cum_qty": filled,
            "last_qty": filled,
            "last_price": 70000.0,
            "exec_id": format!("T-{order_id}"),
            "time_in_force": "GTC",
        }))
    };

    state.command_responses.lock().await.submit =
        OrderCommandResponse::Body(r#"{"error":[],"result":{"txid":["ORESTO-AAAAA-AAAAAA"]}}"#);
    client
        .submit_order(submit_order_command(&cached_order(
            earlier_is_quote_quantity,
        )))
        .unwrap();
    wait_for_count(&state.submit_request_count, 1).await;
    state
        .ws_message_tx
        .send(frame(
            RESTORED_VENUE_ORDER_ID,
            if close == "filled" { "trade" } else { close },
            close,
            10.0,
        ))
        .unwrap();
    recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Canceled(_) | OrderEventAny::Filled(_))
                | ExecutionEvent::Report(ExecutionReport::Order(_))
        )
    })
    .await;

    state.command_responses.lock().await.submit =
        OrderCommandResponse::Body(r#"{"error":[],"result":{"txid":["ONEWVO-BBBBB-BBBBBB"]}}"#);
    client
        .submit_order(submit_order_command(&cached_order(true)))
        .unwrap();
    wait_for_count(&state.submit_request_count, 2).await;
    for message in [
        frame(RESTORED_VENUE_ORDER_ID, "trade", "filled", 10.0),
        frame(RESTORED_VENUE_ORDER_ID, close, close, 10.0),
        frame(REUSING_VENUE_ORDER_ID, "trade", "filled", 4.0),
    ] {
        state.ws_message_tx.send(message).unwrap();
    }

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report))
            if report.venue_order_id == VenueOrderId::from(REUSING_VENUE_ORDER_ID))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        panic!("expected the order's report, was {event:?}");
    };

    assert_eq!(
        (
            report.client_order_id,
            report.order_status,
            report.quantity,
            report.filled_qty,
        ),
        (
            Some(client_order_id),
            OrderStatus::Filled,
            Quantity::from("4"),
            Quantity::from("4"),
        ),
    );
}

/// When an open-order check reads a restored order's open row, which states a filled quantity,
/// relative to the trade that filled it.
#[derive(Clone, Copy, Debug)]
enum OpenOrderCheck {
    /// Before the trade's frame arrives, with 0.4 filled at Kraken.
    BeforeTrade,
    /// Before the trade's frame arrives, with 0.4 filled before the restart and 0.7 at Kraken.
    BeforeTradeAfterCachedFill,
    /// After the trade's frame applied.
    AfterTrade,
}

/// Runs the periodic open-order check against the registered client and processes its events, as
/// the node does.
#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test only runs mock venue tasks during the await"
)]
async fn check_open_orders_once(manager: &mut ExecutionManager, harness: &ExecutionHarness) {
    let events = {
        let engine = harness.exec_engine().borrow();
        let clients = engine.get_all_clients();
        manager.check_open_orders(&clients).await
    };

    for event in &events {
        harness.exec_engine().borrow_mut().process(event);
    }
}

/// A manager whose open-order check reads every cached open order, open orders only when
/// `open_only`.
fn open_check_manager(harness: &ExecutionHarness, open_only: bool) -> ExecutionManager {
    spot_manager(
        harness,
        ExecutionManagerConfig {
            open_check_threshold_ns: DurationNanos::default(),
            open_check_open_only: open_only,
            ..Default::default()
        },
    )
}

/// An open-order check that reads a restored order's open row with a filled quantity infers no
/// fill, so the trade the stream delivers books once, whether its frame arrives before or after
/// the check and whether the check reads closed orders too.
#[rstest]
#[case::before_trade_open_only(OpenOrderCheck::BeforeTrade, true)]
#[case::before_trade_with_closed_orders(OpenOrderCheck::BeforeTrade, false)]
#[case::before_trade_after_cached_fill(OpenOrderCheck::BeforeTradeAfterCachedFill, true)]
#[case::after_trade(OpenOrderCheck::AfterTrade, true)]
#[tokio::test]
async fn test_spot_open_order_check_books_a_streamed_trade_once(
    #[case] check: OpenOrderCheck,
    #[case] open_only: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(
        harness.cache(),
        &instrument,
        CachedSpotOrder::Accepted,
        client_order_id,
    );

    let (vol_exec, trade, expected_filled, expected_trade_ids) = match check {
        OpenOrderCheck::BeforeTradeAfterCachedFill => {
            let cached_fill =
                restored_order_cached_fill(harness.cache(), &instrument, client_order_id);
            harness.exec_engine().borrow_mut().process(&cached_fill);

            (
                "0.70000000",
                restored_order_trade(&instrument, RESTORED_TRADE_ID, dec!(0.3), dec!(0.7)),
                dec!(0.7),
                vec![
                    TradeId::from(RESTORED_CACHED_TRADE_ID),
                    TradeId::from(RESTORED_TRADE_ID),
                ],
            )
        }
        OpenOrderCheck::BeforeTrade | OpenOrderCheck::AfterTrade => (
            "0.40000000",
            restored_order_trade_frame(&instrument, None),
            dec!(0.4),
            vec![TradeId::from(RESTORED_TRADE_ID)],
        ),
    };

    connect_restarted_spot_client(&harness, addr, false).await;
    end_startup_read(&harness).await;
    *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
        "1.00000000",
        vol_exec,
        false,
        now_secs(),
    ));
    let mut manager = open_check_manager(&harness, open_only);

    let traded = |cache: &Cache| {
        cache.order(&client_order_id).is_some_and(|order| {
            order
                .trade_ids()
                .contains(&&TradeId::from(RESTORED_TRADE_ID))
        })
    };

    if matches!(check, OpenOrderCheck::AfterTrade) {
        state.ws_message_tx.send(trade.clone()).unwrap();
        assert!(harness.pump_until(Duration::from_secs(5), traded).await);
    }

    check_open_orders_once(&mut manager, &harness).await;

    if !matches!(check, OpenOrderCheck::AfterTrade) {
        state.ws_message_tx.send(trade).unwrap();
        assert!(harness.pump_until(Duration::from_secs(5), traded).await);
    }

    harness.pump_for(Duration::from_millis(300)).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        (cached.status(), cached.filled_qty().as_decimal()),
        (OrderStatus::PartiallyFilled, expected_filled),
    );
    assert_eq!(
        cached.trade_ids(),
        expected_trade_ids.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        signed_open_qty(&cache, instrument.id()),
        -expected_filled,
        "the position moves by each fill once",
    );
}

/// An open-order check that reads the open row of an order the client did not restore, with a
/// filled quantity, infers no fill for it either: the stream reports the order's trade.
#[rstest]
#[case::external(CachedSpotOrder::External)]
#[case::reconciled(CachedSpotOrder::Reconciled)]
#[tokio::test]
async fn test_spot_open_order_check_infers_no_fill_of_an_unrestored_order(
    #[case] kind: CachedSpotOrder,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let harness = spot_harness(&instrument);
    let client_order_id = ClientOrderId::from(RESTORED_CLIENT_ORDER_ID);
    add_cached_spot_order(harness.cache(), &instrument, kind, client_order_id);
    connect_restarted_spot_client(&harness, addr, false).await;
    *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
        "1.00000000",
        "0.40000000",
        false,
        now_secs(),
    ));
    let before = event_types(&harness.cache().borrow().order(&client_order_id).unwrap());
    let mut manager = open_check_manager(&harness, true);

    check_open_orders_once(&mut manager, &harness).await;

    let cache = harness.cache().borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        (event_types(&cached), cached.filled_qty().as_decimal()),
        (before, dec!(0)),
    );
}

/// How the Spot client reads an order's row.
#[derive(Clone, Copy, Debug)]
enum OrderRowRead {
    MassStatus,
    OpenOrders,
    OpenAndClosedOrders,
    SingleOrder,
}

/// An open row with a filled quantity reports accepted with that filled quantity in every read,
/// the startup mass status included, so reconciliation infers no fill from the row alone.
#[rstest]
#[case::mass_status(OrderRowRead::MassStatus)]
#[case::open_orders(OrderRowRead::OpenOrders)]
#[case::open_and_closed_orders(OrderRowRead::OpenAndClosedOrders)]
#[case::single_order(OrderRowRead::SingleOrder)]
#[tokio::test]
async fn test_spot_open_row_with_a_fill_reports_accepted_in_every_read(#[case] read: OrderRowRead) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    *state.spot_open_orders_json.lock().await = Some(restored_order_rows_json(
        "1.00000000",
        "0.40000000",
        false,
        now_secs(),
    ));

    let reports_command = |open_only| {
        GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            open_only,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    let reports: Vec<OrderStatusReport> = match read {
        OrderRowRead::MassStatus => client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap()
            .order_reports()
            .into_values()
            .collect(),
        OrderRowRead::OpenOrders => client
            .generate_order_status_reports(&reports_command(true))
            .await
            .unwrap(),
        OrderRowRead::OpenAndClosedOrders => client
            .generate_order_status_reports(&reports_command(false))
            .await
            .unwrap(),
        OrderRowRead::SingleOrder => client
            .generate_order_status_report(&GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(test_spot_instrument_id()),
                None,
                Some(VenueOrderId::from(RESTORED_VENUE_ORDER_ID)),
                None,
                None,
                None,
            ))
            .await
            .unwrap()
            .into_iter()
            .collect(),
    };

    assert_eq!(
        reports
            .iter()
            .map(|report| (
                report.venue_order_id,
                report.order_status,
                report.filled_qty.as_decimal()
            ))
            .collect::<Vec<_>>(),
        [(
            VenueOrderId::from(RESTORED_VENUE_ORDER_ID),
            OrderStatus::Accepted,
            dec!(0.4)
        )],
    );
}

fn futures_open_positions_json(symbol: &str) -> String {
    format!(
        r#"{{"result":"success","openPositions":[{{"side":"long","symbol":"{symbol}","price":27500.5,"fillTime":"2023-04-07T15:45:10.739Z","size":1000,"unrealizedFunding":0.0}}]}}"#
    )
}

fn futures_open_orders_json(order_id: &str, symbol: &str) -> String {
    futures_open_orders_json_rows(&[(order_id, symbol)])
}

/// An open-orders response with one resting 1,000-contract buy per `(order_id, symbol)`.
fn futures_open_orders_json_rows(rows: &[(&str, &str)]) -> String {
    let orders: Vec<String> = rows
        .iter()
        .map(|(order_id, symbol)| {
            format!(
                r#"{{"order_id":"{order_id}","symbol":"{symbol}","side":"buy","orderType":"lmt","limitPrice":27500.5,"unfilledSize":1000.0,"receivedTime":"2023-04-07T14:15:30.250Z","status":"untouched","filledSize":0.0,"reduceOnly":false,"lastUpdateTime":"2023-04-07T14:15:30.250Z"}}"#
            )
        })
        .collect();

    format!(
        r#"{{"result":"success","openOrders":[{}]}}"#,
        orders.join(",")
    )
}

/// An in-scope open order the client cannot resolve fails the read, as it does on spot.
///
/// Dropped from a successful return, the order would read to reconciliation as one the venue never
/// had, and a live order could be resolved as missing.
#[rstest]
#[tokio::test]
async fn test_futures_open_order_reports_error_on_unresolved_symbol() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-UNRESOLVED", "PF_UNKNOWNUSD"));

    let error = client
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
        .expect_err("an unresolvable in-scope open order must fail the read");

    assert!(
        error
            .to_string()
            .contains("OpenOrders: instrument not in cache for futures symbol PF_UNKNOWNUSD"),
        "unexpected error: {error}"
    );
}

/// An in-scope position the client cannot resolve fails the read as well.
#[rstest]
#[tokio::test]
async fn test_futures_position_reports_error_on_unresolved_symbol() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_positions_json.lock().await = Some(load_test_data(
        "http_futures_open_positions_unresolved.json",
    ));

    let error = client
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
        .expect_err("an unresolvable in-scope position must fail the read");

    assert!(
        error
            .to_string()
            .contains("OpenPositions: instrument not in cache for futures symbol PF_UNKNOWNUSD"),
        "unexpected error: {error}"
    );
}

/// Out of scope, an unresolvable row is skipped: a scoped read only reports its own instrument.
#[rstest]
#[tokio::test]
async fn test_futures_scoped_open_order_read_skips_an_unresolved_row_of_another_symbol() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(load_test_data(
        "http_futures_open_orders_held_and_unresolved.json",
    ));

    let reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            true,
            Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("a scoped read ignores rows of other symbols, resolvable or not");

    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("V-HELD"));
}

/// The single-order lookup is scoped to the command's instrument, so an unresolvable open order on
/// another contract is out of scope for it rather than failing it.
#[rstest]
#[tokio::test]
async fn test_futures_order_status_report_lookup_is_scoped_to_its_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(load_test_data(
        "http_futures_open_orders_held_and_unresolved.json",
    ));

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        None,
        Some(VenueOrderId::from("V-HELD")),
        None,
        None,
        None,
    );

    let report = client
        .generate_order_status_report(&cmd)
        .await
        .expect("an unresolvable order on another contract is out of scope")
        .expect("the held order is reported");

    assert_eq!(report.venue_order_id, VenueOrderId::from("V-HELD"));
}

/// The same scope for `query_order`, which reads the queried instrument's open orders.
#[rstest]
#[tokio::test]
async fn test_futures_query_order_is_scoped_to_its_instrument() {
    let (client, mut rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(load_test_data(
        "http_futures_open_orders_held_and_unresolved.json",
    ));

    client
        .query_order(QueryOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from("PI_XBTUSD.KRAKEN"),
            ClientOrderId::new("O-QUERY-1"),
            Some(VenueOrderId::from("V-HELD")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        panic!("expected an order status report, received {event:?}");
    };

    assert_eq!(report.venue_order_id, VenueOrderId::from("V-HELD"));
}

/// The spot single-order status lookup reads only the queried instrument's orders, so an
/// unresolvable open order on another pair is out of scope for it rather than failing it. An
/// unscoped lookup still reads that order and fails.
#[rstest]
#[case::scoped(Some(InstrumentId::from("BTC/USDT.KRAKEN")), true)]
#[case::unscoped(None, false)]
#[tokio::test]
async fn test_spot_order_status_report_lookup_is_scoped_to_its_instrument(
    #[case] instrument_id: Option<InstrumentId>,
    #[case] reported: bool,
) {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await =
        Some(load_test_data("http_open_orders_held_and_unresolved.json"));

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id,
        None,
        Some(VenueOrderId::from("OHELD1-AAAAA-AAAAAA")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;
    if reported {
        let report = result
            .expect("an unresolvable order on another pair is out of scope")
            .expect("the held order is reported");
        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from("OHELD1-AAAAA-AAAAAA")
        );
    } else {
        let error = result.expect_err("an unscoped lookup reads the unresolvable order");
        assert!(
            format!("{error:#}").contains("instrument not in cache for pair NOSUCHPAIR"),
            "{error:#}"
        );
    }
}

/// A scoped spot lookup reads past an unresolvable open order on another pair into the closed
/// orders, so an order that has closed is still found.
#[rstest]
#[tokio::test]
async fn test_spot_order_status_report_lookup_reaches_closed_orders_past_an_unresolved_pair() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await =
        Some(load_test_data("http_open_orders_held_and_unresolved.json"));
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_spot_instrument_id()),
        None,
        Some(VenueOrderId::from("OCLOSED-0")),
        None,
        None,
        None,
    );

    let report = client
        .generate_order_status_report(&cmd)
        .await
        .expect("an unresolvable order on another pair is out of scope")
        .expect("the closed order is reported");
    assert_eq!(report.venue_order_id, VenueOrderId::from("OCLOSED-0"));
}

/// A spot lookup scoped to a futures instrument, which the spot client never holds, reads nothing
/// and reports no order, even for a venue order ID one of its own pairs carries.
#[rstest]
#[tokio::test]
async fn test_spot_order_status_report_lookup_for_an_unheld_instrument_reads_nothing() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        None,
        Some(VenueOrderId::from("O26VBY-ISGAE-JP5TLU")),
        None,
        None,
        None,
    );

    let report = client.generate_order_status_report(&cmd).await.unwrap();

    assert!(report.is_none(), "{report:?}");
    assert!(
        state.collection_request_ts.lock().await.is_none(),
        "no open orders are read for an instrument the client does not hold"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_query_order_is_scoped_to_its_instrument() {
    let (client, mut rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await =
        Some(load_test_data("http_open_orders_held_and_unresolved.json"));

    client
        .query_order(QueryOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("S-001"),
            test_spot_instrument_id(),
            ClientOrderId::new("O-QUERY-1"),
            Some(VenueOrderId::from("OHELD1-AAAAA-AAAAAA")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        panic!("expected an order status report, received {event:?}");
    };

    assert_eq!(
        report.venue_order_id,
        VenueOrderId::from("OHELD1-AAAAA-AAAAAA")
    );
}

/// A read over the open orders, by the path the engine takes.
#[derive(Clone, Copy, Debug)]
enum OpenOrderRead {
    /// `generate_order_status_reports` with `open_only`, scoped to the instrument when given.
    Bulk(Option<&'static str>),
    /// `generate_order_status_report` for a venue order ID, scoped to its instrument.
    Lookup(&'static str, &'static str),
    MassStatus,
}

/// Runs `read` and returns the venue order IDs of the order reports it yields.
async fn read_open_orders(
    client: &dyn ExecutionClient,
    read: OpenOrderRead,
) -> anyhow::Result<Vec<VenueOrderId>> {
    let venue_order_ids = match read {
        OpenOrderRead::Bulk(instrument_id) => {
            let cmd = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                true,
                instrument_id.map(InstrumentId::from),
                None,
                None,
                None,
                None,
                None,
            );

            client
                .generate_order_status_reports(&cmd)
                .await?
                .into_iter()
                .map(|report| report.venue_order_id)
                .collect()
        }
        OpenOrderRead::Lookup(instrument_id, venue_order_id) => {
            let cmd = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(InstrumentId::from(instrument_id)),
                None,
                Some(VenueOrderId::from(venue_order_id)),
                None,
                None,
                None,
            );

            client
                .generate_order_status_report(&cmd)
                .await?
                .into_iter()
                .map(|report| report.venue_order_id)
                .collect()
        }
        OpenOrderRead::MassStatus => client
            .generate_mass_status(None)
            .await?
            .expect("mass status available")
            .order_reports()
            .keys()
            .copied()
            .collect(),
    };

    Ok(venue_order_ids)
}

/// An in-scope spot open order that resolves but cannot be parsed fails the read on every path,
/// since dropped it would read to reconciliation as an order the venue does not have. A read scoped
/// to another pair leaves it out of scope.
#[rstest]
#[case::bulk_unscoped(
    OpenOrderRead::Bulk(None),
    Err("OpenOrders: failed to parse order OBADVL-CCCCC-CCCCCC")
)]
#[case::bulk_scoped_to_another_pair(OpenOrderRead::Bulk(Some("BTC/USDT.KRAKEN")), Ok(&["OHELD1-AAAAA-AAAAAA"][..]))]
#[case::lookup_on_its_pair(
    OpenOrderRead::Lookup("ETH/USDT.KRAKEN", "OBADVL-CCCCC-CCCCCC"),
    Err("OpenOrders: failed to parse order OBADVL-CCCCC-CCCCCC")
)]
#[case::mass_status(
    OpenOrderRead::MassStatus,
    Err("OpenOrders: failed to parse order OBADVL-CCCCC-CCCCCC")
)]
#[tokio::test]
async fn test_spot_open_order_reads_fail_on_an_unparsable_order(
    #[case] read: OpenOrderRead,
    #[case] expected: Result<&[&str], &str>,
) {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await =
        Some(load_test_data("http_open_orders_unparsable.json"));

    let result = read_open_orders(&client, read).await;

    match expected {
        Ok(venue_order_ids) => {
            let expected: Vec<VenueOrderId> = venue_order_ids
                .iter()
                .map(|id| VenueOrderId::from(*id))
                .collect();
            assert_eq!(result.unwrap(), expected);
        }
        Err(message) => {
            let error = result.expect_err("the unparsable open order fails the read");
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
    }
}

/// A spot closed order that cannot be parsed is skipped and leaves the set incomplete, while the
/// rest of the read stands.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_skips_an_unparsable_closed_order_as_incomplete() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.closed_orders_json.lock().await =
        Some(load_test_data("http_closed_orders_unparsable.json"));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    let order_reports = mass_status.order_reports();
    assert!(order_reports.contains_key(&VenueOrderId::from("OCLGOD-DDDDD-DDDDDD")));
    assert!(!order_reports.contains_key(&VenueOrderId::from("OCLBAD-EEEEE-EEEEEE")));
    assert!(!mass_status.reports_complete());
}

/// A spot open order whose venue order ID the model cannot hold fails the read like any other open
/// order it cannot parse: dropped, it reads to reconciliation as an order the venue does not have.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_fails_on_an_open_order_with_an_invalid_order_id() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await =
        Some(spot_open_order_json(OrderSide::Buy, "open").replace("OOPEN-BBBBB-BBBBBB", ""));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("Invalid order_id '' in Kraken spot order"),
        "{error:#}"
    );
}

/// A spot closed order with an invalid order ID is skipped and leaves the set incomplete.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_skips_a_closed_row_with_an_invalid_order_id_as_incomplete() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await = Some(EMPTY_SPOT_OPEN_ORDERS.to_string());
    *state.closed_orders_json.lock().await = Some(spot_closed_sell_json(""));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    assert!(mass_status.order_reports().is_empty());
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_spot_mass_status_skips_a_fill_with_an_invalid_order_id_as_incomplete() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.trades_history_json.lock().await =
        Some(spot_trades_json(&["XBTUSDT"]).replace("O26VBY-ISGAE-JP5TLU", ""));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("mass status available");

    assert!(mass_status.fill_reports().is_empty());
    assert!(!mass_status.reports_complete());
}

/// A spot trade whose history key is not a valid trade id is skipped and leaves the set incomplete,
/// and its sibling on the page still reports.
#[rstest]
#[case::blank("   ")]
#[case::non_ascii("TTRADE-\u{e9}")]
#[tokio::test]
async fn test_spot_mass_status_skips_a_fill_with_an_invalid_trade_id_as_incomplete(
    #[case] trade_id: &str,
) {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.trades_history_json.lock().await = Some(
        spot_trades_json(&["XBTUSDT", "XBTUSDT"])
            .replace("\"TTRADE-0\"", &format!("\"{trade_id}\"")),
    );

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("mass status available");

    let trade_ids: Vec<TradeId> = mass_status
        .fill_reports()
        .values()
        .flatten()
        .map(|report| report.trade_id)
        .collect();
    assert_eq!(trade_ids, [TradeId::from("TTRADE-1")]);
    assert!(!mass_status.reports_complete());
}

/// What a single-order lookup answers for an order its read did not return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LookupAnswer {
    /// `Ok(None)`: the venue has no such order.
    Absent,
    /// An error, so reconciliation defers.
    Deferred,
    /// The order's report.
    Found,
}

fn assert_lookup_answer(
    result: anyhow::Result<Option<OrderStatusReport>>,
    expected: LookupAnswer,
    venue_order_id: &str,
) {
    match (expected, result) {
        (LookupAnswer::Absent, Ok(None)) => {}
        (LookupAnswer::Found, Ok(Some(report))) => {
            assert_eq!(report.venue_order_id, VenueOrderId::from(venue_order_id));
        }
        (LookupAnswer::Deferred, Err(e)) => {
            assert!(
                format!("{e:#}").contains("does not rule"),
                "unexpected error: {e:#}"
            );
        }
        (expected, result) => panic!("expected {expected:?}, received {result:?}"),
    }
}

/// How the spot closed-order read in a lookup test is set up.
#[derive(Clone, Copy, Debug)]
enum SpotLookupRead {
    /// Every closed order parses.
    Complete,
    /// One closed order, `OCLBAD-EEEEE-EEEEEE`, cannot be parsed.
    UnparsableClosedOrder,
    /// The venue never returns an empty page, so the walk stops at its cap.
    PageCap,
    /// One closed order, `OCLOSED-0`, names a pair the client cannot resolve.
    UnresolvedClosedOrder,
    /// One open order, `OUNRES-BBBBB-BBBBBB`, names a pair the client cannot resolve.
    UnresolvedOpenOrder,
}

/// The spot lookup answers that the venue has no such order only from a read that rules the order
/// out: a closed order that cannot be parsed or resolved, or an open one that cannot be resolved,
/// rules out every other order with a venue order ID, but not itself nor an order without one, and
/// a walk cut short at its page cap rules out none.
#[rstest]
#[case::complete_read(
    SpotLookupRead::Complete,
    Some("OTARGT-AAAAA-AAAAAA"),
    LookupAnswer::Absent
)]
#[case::unparsable_row_of_another_order(
    SpotLookupRead::UnparsableClosedOrder,
    Some("OTARGT-AAAAA-AAAAAA"),
    LookupAnswer::Absent
)]
#[case::unparsable_row_of_the_order(
    SpotLookupRead::UnparsableClosedOrder,
    Some("OCLBAD-EEEEE-EEEEEE"),
    LookupAnswer::Deferred
)]
#[case::order_without_venue_id_beside_an_unparsable_row(
    SpotLookupRead::UnparsableClosedOrder,
    None,
    LookupAnswer::Deferred
)]
#[case::page_cap(
    SpotLookupRead::PageCap,
    Some("OTARGT-AAAAA-AAAAAA"),
    LookupAnswer::Deferred
)]
#[case::unresolved_row_of_another_order(
    SpotLookupRead::UnresolvedClosedOrder,
    Some("OTARGT-AAAAA-AAAAAA"),
    LookupAnswer::Absent
)]
#[case::unresolved_row_of_the_order(
    SpotLookupRead::UnresolvedClosedOrder,
    Some("OCLOSED-0"),
    LookupAnswer::Deferred
)]
#[case::unresolved_open_row_of_another_order(
    SpotLookupRead::UnresolvedOpenOrder,
    Some("OTARGT-AAAAA-AAAAAA"),
    LookupAnswer::Absent
)]
#[case::unresolved_open_row_of_the_order(
    SpotLookupRead::UnresolvedOpenOrder,
    Some("OUNRES-BBBBB-BBBBBB"),
    LookupAnswer::Deferred
)]
#[tokio::test]
async fn test_spot_order_lookup_reports_absence_only_from_a_read_that_rules_the_order_out(
    #[case] read: SpotLookupRead,
    #[case] venue_order_id: Option<&str>,
    #[case] expected: LookupAnswer,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_unthrottled_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("spot-lookup-1");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);
    if let Some(venue_order_id) = venue_order_id {
        set_venue_order_id_on_cached_order(&cache, &order, venue_order_id);
    }

    match read {
        SpotLookupRead::Complete => {
            *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));
        }
        SpotLookupRead::UnparsableClosedOrder => {
            *state.closed_orders_json.lock().await =
                Some(load_test_data("http_closed_orders_unparsable.json"));
        }
        SpotLookupRead::PageCap => {
            state.closed_orders_repeat.store(true, Ordering::Relaxed);
            *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));
        }
        SpotLookupRead::UnresolvedClosedOrder => {
            *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["NOSUCHPAIR"]));
        }
        SpotLookupRead::UnresolvedOpenOrder => {
            *state.spot_open_orders_json.lock().await =
                Some(load_test_data("http_open_orders_held_and_unresolved.json"));
            *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));
        }
    }

    // As the engine's targeted query does, the command carries the order's venue order ID
    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_spot_instrument_id()),
        Some(client_order_id),
        venue_order_id.map(VenueOrderId::from),
        None,
        None,
        None,
    );

    let result = tokio::time::timeout(
        Duration::from_secs(120),
        client.generate_order_status_report(&cmd),
    )
    .await
    .expect("the lookup must return");

    assert_lookup_answer(result, expected, venue_order_id.unwrap_or_default());
}

/// The earliest venue time of the futures order in a lookup test, in milliseconds.
const FUTURES_LOOKUP_ORDER_MS: i64 = 1_700_000_000_000;

/// How the futures order read in a lookup test is set up.
#[derive(Clone, Copy, Debug)]
enum FuturesLookupRead {
    /// The history holds another order's event and no continuation token.
    Complete,
    /// A page with a continuation token whose oldest event lies this many seconds before the
    /// order's earliest venue time.
    TokenPageFrom(i64),
    /// A page with a continuation token and no events.
    TokenPageWithoutEvents,
    /// The order's own event on a page with a continuation token.
    OrderOnTokenPage,
    /// A history row of a kind the documentation does not list, which rules out no order.
    UndocumentedRow,
    /// A history row whose direction the venue could not decode, of this order.
    UndecodableRowOf(&'static str),
    /// The open orders list an unsized reduce-only trigger, `V-TRIGGER`, the read skips.
    SkippedTrigger,
    /// A history row of this order on a contract the client cannot resolve.
    UnresolvedRowOf(&'static str),
    /// An open order, `V-UNRESOLVED`, on a contract the client cannot resolve.
    UnresolvedOpenOrder,
    /// A history row of this order that cannot be parsed, its quantity negative.
    UnparsableRowOf(&'static str),
    /// A history row of this order whose payload does not decode.
    UnreadableRowOf(&'static str),
    /// A history row of this order whose payload does not decode, newer than a readable row of
    /// the order, which then does not answer for it.
    UnreadableRowOver(&'static str),
}

/// The futures lookup answers that the venue has no such order only from a read that rules the
/// order out. A history page handed back with a continuation token holds the newest events, so it
/// rules out an order placed after its oldest event by more than the clock skew allowance, and a
/// page with no events rules out none. A skipped row, one the client cannot resolve or parse
/// included, rules out every other order with a venue order ID, and a row naming no order, or any
/// row of an undocumented kind, rules out none. An order the cut-short read returns is reported.
#[rstest]
#[case::complete_read(FuturesLookupRead::Complete, "V-LOOKUP-1", LookupAnswer::Absent)]
#[case::token_page_reaching_past_the_order(
    FuturesLookupRead::TokenPageFrom(61),
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::token_page_within_the_skew(
    FuturesLookupRead::TokenPageFrom(60),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::token_page_after_the_order(
    FuturesLookupRead::TokenPageFrom(-10),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::token_page_without_events(
    FuturesLookupRead::TokenPageWithoutEvents,
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::order_on_a_token_page(
    FuturesLookupRead::OrderOnTokenPage,
    "V-LOOKUP-1",
    LookupAnswer::Found
)]
#[case::undocumented_row(
    FuturesLookupRead::UndocumentedRow,
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::undecodable_row_of_another_order(
    FuturesLookupRead::UndecodableRowOf("V-OTHER-1"),
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::undecodable_row_of_the_order(
    FuturesLookupRead::UndecodableRowOf("V-LOOKUP-1"),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::skipped_trigger_of_another_order(
    FuturesLookupRead::SkippedTrigger,
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::skipped_trigger_is_the_order(
    FuturesLookupRead::SkippedTrigger,
    "V-TRIGGER",
    LookupAnswer::Deferred
)]
#[case::unresolved_row_of_another_order(
    FuturesLookupRead::UnresolvedRowOf("V-OTHER-1"),
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::unresolved_row_of_the_order(
    FuturesLookupRead::UnresolvedRowOf("V-LOOKUP-1"),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::unresolved_open_order_of_another_order(
    FuturesLookupRead::UnresolvedOpenOrder,
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::unresolved_open_order_is_the_order(
    FuturesLookupRead::UnresolvedOpenOrder,
    "V-UNRESOLVED",
    LookupAnswer::Deferred
)]
#[case::unparsable_row_of_another_order(
    FuturesLookupRead::UnparsableRowOf("V-OTHER-1"),
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::unparsable_row_of_the_order(
    FuturesLookupRead::UnparsableRowOf("V-LOOKUP-1"),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::unreadable_row_of_another_order(
    FuturesLookupRead::UnreadableRowOf("V-OTHER-1"),
    "V-LOOKUP-1",
    LookupAnswer::Absent
)]
#[case::unreadable_row_of_the_order(
    FuturesLookupRead::UnreadableRowOf("V-LOOKUP-1"),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[case::unreadable_row_over_the_order(
    FuturesLookupRead::UnreadableRowOver("V-LOOKUP-1"),
    "V-LOOKUP-1",
    LookupAnswer::Deferred
)]
#[tokio::test]
async fn test_futures_order_lookup_reports_absence_only_from_a_read_that_rules_the_order_out(
    #[case] read: FuturesLookupRead,
    #[case] venue_order_id: &str,
    #[case] expected: LookupAnswer,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new("futures-lookup-1");
    let placed = UnixNanos::from(FUTURES_LOOKUP_ORDER_MS as u64 * 1_000_000);
    let order = add_futures_limit_order_created_at(
        &cache,
        client_order_id,
        test_instrument_id(),
        OrderSide::Buy,
        test_strategy_id(),
        placed,
    );
    accept_cached_order_at(&cache, &order, venue_order_id, placed);

    let other_event = |ts_ms: i64| {
        futures_history_element(
            "OrderCancelled",
            "e-other",
            "V-OTHER-2",
            "PI_XBTUSD",
            "1000",
            "0",
            ts_ms,
        )
    };

    let history = match read {
        FuturesLookupRead::Complete => {
            futures_order_history_json(&[other_event(FUTURES_LOOKUP_ORDER_MS)])
        }
        FuturesLookupRead::TokenPageFrom(seconds_before) => {
            futures_order_history_json_with_token(&[other_event(
                FUTURES_LOOKUP_ORDER_MS - seconds_before * 1_000,
            )])
        }
        FuturesLookupRead::TokenPageWithoutEvents => futures_order_history_json_with_token(&[]),
        FuturesLookupRead::OrderOnTokenPage => {
            futures_order_history_json_with_token(&[futures_history_element(
                "OrderCancelled",
                "e-own",
                venue_order_id,
                "PI_XBTUSD",
                "1000",
                "0",
                FUTURES_LOOKUP_ORDER_MS + 1_000,
            )])
        }
        FuturesLookupRead::UndocumentedRow => {
            futures_order_history_json(&[futures_history_element(
                "OrderUndocumentedKind",
                "e-undocumented",
                "V-OTHER-3",
                "PI_XBTUSD",
                "1000",
                "0",
                FUTURES_LOOKUP_ORDER_MS,
            )])
        }
        FuturesLookupRead::UndecodableRowOf(order_uid) => {
            futures_order_history_json(&[futures_history_element_sided(
                "OrderCancelled",
                "e-undecodable",
                order_uid,
                "PI_XBTUSD",
                "Sideways",
                "1000",
                "0",
                FUTURES_LOOKUP_ORDER_MS,
            )])
        }
        FuturesLookupRead::SkippedTrigger => {
            *state.futures_open_orders_json.lock().await = Some(load_test_data(
                "http_futures_open_orders_unsized_trigger.json",
            ));
            futures_order_history_json(&[])
        }
        FuturesLookupRead::UnparsableRowOf(order_uid) => {
            futures_order_history_json(&[futures_history_element(
                "OrderCancelled",
                "e-unparsable",
                order_uid,
                "PI_XBTUSD",
                "-1",
                "0",
                FUTURES_LOOKUP_ORDER_MS,
            )])
        }
        FuturesLookupRead::UnresolvedOpenOrder => {
            *state.futures_open_orders_json.lock().await =
                Some(futures_open_orders_json("V-UNRESOLVED", "PF_NOSUCHUSD"));
            futures_order_history_json(&[])
        }
        FuturesLookupRead::UnreadableRowOf(order_uid) => {
            futures_order_history_json(&[futures_history_element(
                "OrderCancelled",
                "e-unreadable",
                order_uid,
                "PI_XBTUSD",
                "oops",
                "0",
                FUTURES_LOOKUP_ORDER_MS,
            )])
        }
        FuturesLookupRead::UnreadableRowOver(order_uid) => futures_order_history_json(&[
            futures_history_element(
                "OrderCancelled",
                "e-unreadable",
                order_uid,
                "PI_XBTUSD",
                "oops",
                "0",
                FUTURES_LOOKUP_ORDER_MS + 1_000,
            ),
            futures_history_element(
                "OrderPlaced",
                "e-readable",
                order_uid,
                "PI_XBTUSD",
                "1000",
                "0",
                FUTURES_LOOKUP_ORDER_MS,
            ),
        ]),
        FuturesLookupRead::UnresolvedRowOf(order_uid) => {
            futures_order_history_json(&[futures_history_element(
                "OrderCancelled",
                "e-unresolved",
                order_uid,
                "PF_NOSUCHUSD",
                "1000",
                "0",
                FUTURES_LOOKUP_ORDER_MS,
            )])
        }
    };

    *state.futures_order_history_json.lock().await = Some(history);

    // As the engine's targeted query does, the command carries the order's venue order ID
    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        Some(VenueOrderId::from(venue_order_id)),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    assert_lookup_answer(result, expected, venue_order_id);
}

/// A cut-short read rules out an order only if it reaches back past the earlier of the order's
/// creation and acceptance. An order adopted from a venue report is created on the node after the
/// venue accepted it, and one the node submits is created before it, so each is dated from the
/// earlier time.
#[rstest]
#[case::adopted_page_reaching_past_the_acceptance(120, -61, LookupAnswer::Absent)]
#[case::adopted_page_starting_after_the_acceptance(120, 30, LookupAnswer::Deferred)]
#[case::submitted_page_reaching_past_the_creation(-120, -181, LookupAnswer::Absent)]
#[case::submitted_page_starting_after_the_creation(-120, -90, LookupAnswer::Deferred)]
#[tokio::test]
async fn test_futures_order_lookup_dates_an_order_from_its_earlier_known_time(
    #[case] created_after_acceptance_secs: i64,
    #[case] page_starts_after_acceptance_secs: i64,
    #[case] expected: LookupAnswer,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new("futures-lookup-dated");
    let accepted_ms = FUTURES_LOOKUP_ORDER_MS;
    let order = add_futures_limit_order_created_at(
        &cache,
        client_order_id,
        test_instrument_id(),
        OrderSide::Buy,
        test_strategy_id(),
        UnixNanos::from((accepted_ms + created_after_acceptance_secs * 1_000) as u64 * 1_000_000),
    );
    accept_cached_order_at(
        &cache,
        &order,
        "V-DATED-1",
        UnixNanos::from(accepted_ms as u64 * 1_000_000),
    );
    *state.futures_order_history_json.lock().await =
        Some(futures_order_history_json_with_token(&[
            futures_history_element(
                "OrderCancelled",
                "e-other",
                "V-OTHER-2",
                "PI_XBTUSD",
                "1000",
                "0",
                accepted_ms + page_starts_after_acceptance_secs * 1_000,
            ),
        ]));

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        Some(VenueOrderId::from("V-DATED-1")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    assert_lookup_answer(result, expected, "V-DATED-1");
}

/// Spot and Futures share the `KRAKEN` venue, so each client is asked about the other's orders and
/// answers that it has none. An instrument of its own product the listing lacks reads nothing, so
/// a lookup there rules out nothing and defers.
#[rstest]
#[case::spot_client_other_product(false, "PI_XBTUSD.KRAKEN", LookupAnswer::Absent)]
#[case::spot_client_own_product_unlisted(false, "DOGE/EUR.KRAKEN", LookupAnswer::Deferred)]
#[case::futures_client_other_product(true, "BTC/USDT.KRAKEN", LookupAnswer::Absent)]
#[case::futures_client_own_product_unlisted(true, "PF_NOSUCHUSD.KRAKEN", LookupAnswer::Deferred)]
#[tokio::test]
async fn test_order_lookup_on_an_instrument_the_client_does_not_hold(
    #[case] futures: bool,
    #[case] instrument_id: &str,
    #[case] expected: LookupAnswer,
) {
    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from(instrument_id)),
        None,
        Some(VenueOrderId::from("V-UNHELD-1")),
        None,
        None,
        None,
    );

    let result = if futures {
        let (client, _rx, _cache, _state) =
            connected_client_with_command_responses(CommandResponses::default()).await;
        client.generate_order_status_report(&cmd).await
    } else {
        let (client, _rx, _cache, _state) =
            connected_spot_client_with_command_responses(CommandResponses::default()).await;
        client.generate_order_status_report(&cmd).await
    };

    assert_lookup_answer(result, expected, "V-UNHELD-1");
}

/// Without a cached order the futures lookup has no placement time to set against a cut-short
/// read, so it reports the order absent only from a complete one.
#[rstest]
#[case::complete_read(false, LookupAnswer::Absent)]
#[case::token_page(true, LookupAnswer::Deferred)]
#[tokio::test]
async fn test_futures_order_lookup_without_a_cached_order_needs_a_complete_read(
    #[case] token_page: bool,
    #[case] expected: LookupAnswer,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let event = futures_history_element(
        "OrderCancelled",
        "e-other",
        "V-OTHER-2",
        "PI_XBTUSD",
        "1000",
        "0",
        FUTURES_LOOKUP_ORDER_MS,
    );
    *state.futures_order_history_json.lock().await = Some(if token_page {
        futures_order_history_json_with_token(&[event])
    } else {
        futures_order_history_json(&[event])
    });

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        Some(VenueOrderId::from("V-UNCACHED-1")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    assert_lookup_answer(result, expected, "V-UNCACHED-1");
}

/// An in-scope futures open order that resolves but cannot be parsed fails the read on every path.
/// A read scoped to another contract leaves it out of scope.
#[rstest]
#[case::bulk_unscoped(
    "http_futures_open_orders_unparsable.json",
    OpenOrderRead::Bulk(None),
    Err("OpenOrders: failed to parse futures order V-UNPARSABLE")
)]
#[case::bulk_scoped_to_another_contract("http_futures_open_orders_unparsable.json", OpenOrderRead::Bulk(Some("PI_XBTUSD.KRAKEN")), Ok(&["V-HELD"][..]))]
#[case::lookup_on_its_contract(
    "http_futures_open_orders_unparsable.json",
    OpenOrderRead::Lookup("PF_ETHUSD.KRAKEN", "V-UNPARSABLE"),
    Err("OpenOrders: failed to parse futures order V-UNPARSABLE")
)]
#[case::mass_status(
    "http_futures_open_orders_unparsable.json",
    OpenOrderRead::MassStatus,
    Err("OpenOrders: failed to parse futures order V-UNPARSABLE")
)]
#[tokio::test]
async fn test_futures_open_order_reads_fail_on_an_unparsable_order(
    #[case] fixture: &str,
    #[case] read: OpenOrderRead,
    #[case] expected: Result<&[&str], &str>,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(load_test_data(fixture));

    let result = read_open_orders(&client, read).await;

    match expected {
        Ok(venue_order_ids) => {
            let expected: Vec<VenueOrderId> = venue_order_ids
                .iter()
                .map(|id| VenueOrderId::from(*id))
                .collect();
            assert_eq!(result.unwrap(), expected);
        }
        Err(message) => {
            let error = result.expect_err("the unparsable open order fails the read");
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
    }
}

/// A futures open order whose venue order ID the model cannot hold fails the read like any other
/// open order it cannot parse.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_fails_on_an_open_order_with_an_invalid_order_id() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(futures_open_orders_json("", "PI_XBTUSD"));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("Invalid order_id '' in Kraken futures open order"),
        "{error:#}"
    );
}

/// An unsized trigger with an invalid venue order ID is skipped like any other, and the
/// unidentified row leaves the set incomplete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_skips_an_unsized_trigger_with_an_invalid_order_id() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(
        load_test_data("http_futures_open_orders_unsized_trigger.json").replace("V-TRIGGER", ""),
    );

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    assert!(mass_status.order_reports().is_empty());
    assert!(!mass_status.reports_complete());
}

/// A futures fill with an invalid venue order ID is skipped and leaves the set incomplete, and its
/// sibling on the page still reports.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_skips_a_fill_with_an_invalid_order_id_as_incomplete() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.fills_response.lock().await = Some(futures_fills_json(&[
        ("f-invalid", "", "5", "27000.0"),
        ("f-sibling", "V-SIBLING", "5", "27000.0"),
    ]));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    let fill_reports = mass_status.fill_reports();
    assert_eq!(fill_reports.len(), 1);
    let sibling_reports = &fill_reports[&VenueOrderId::from("V-SIBLING")];
    assert_eq!(sibling_reports.len(), 1);
    assert_eq!(
        sibling_reports[0].venue_order_id,
        VenueOrderId::from("V-SIBLING")
    );
    assert_eq!(sibling_reports[0].trade_id, TradeId::from("f-sibling"));
    assert!(!mass_status.reports_complete());
}

/// A futures fill whose fill id is not a valid trade id is skipped and leaves the set incomplete,
/// and its sibling on the page still reports.
#[rstest]
#[case::blank("   ")]
#[case::non_ascii("f-\u{e9}")]
#[tokio::test]
async fn test_futures_mass_status_skips_a_fill_with_an_invalid_fill_id_as_incomplete(
    #[case] fill_id: &str,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.fills_response.lock().await = Some(futures_fills_json(&[
        (fill_id, "V-INVALID-FILL", "5", "27000.0"),
        ("f-sibling", "V-SIBLING", "5", "27000.0"),
    ]));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    let fill_reports = mass_status.fill_reports();
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(
        fill_reports[&VenueOrderId::from("V-SIBLING")][0].trade_id,
        TradeId::from("f-sibling")
    );
    assert!(!mass_status.reports_complete());
}

/// What a futures read makes of an unsized trigger.
#[derive(Clone, Copy, Debug)]
enum UnsizedTrigger {
    Skipped,
    SizedAt(&'static str),
    FailsTheRead,
}

/// An untouched reduce-only trigger the venue lists without an unfilled size takes its size from
/// the open position on its contract. With none it has no size to report, so the read skips it,
/// its history rows with it, and leaves the set incomplete rather than failing every futures order
/// read; when the open positions read fails, its size is unknown and the read fails. A trailing stop
/// is such a trigger.
#[rstest]
#[case::flat_contract(None, false, UnsizedTrigger::Skipped)]
#[case::flat_contract_with_a_history_row(None, true, UnsizedTrigger::Skipped)]
#[case::sized_by_its_contract_position(
    Some("http_futures_open_positions_xbtusd.json"),
    false,
    UnsizedTrigger::SizedAt("8000")
)]
#[case::positions_read_fails(
    Some("http_futures_open_positions_error.json"),
    false,
    UnsizedTrigger::FailsTheRead
)]
#[tokio::test]
async fn test_futures_mass_status_skips_an_unsized_trigger_only_on_a_flat_contract(
    #[case] positions_fixture: Option<&str>,
    #[case] history_row: bool,
    #[case] expected: UnsizedTrigger,
    #[values(
        ("take_profit", OrderType::MarketIfTouched),
        ("trailing_stop", OrderType::StopMarket)
    )]
    trigger: (&str, OrderType),
) {
    let (kraken_type, order_type) = trigger;
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let open_orders = load_test_data("http_futures_open_orders_unsized_trigger.json")
        .replace(r#""take_profit""#, &format!(r#""{kraken_type}""#));
    assert!(open_orders.contains(&format!(r#""orderType": "{kraken_type}""#)));
    *state.futures_open_orders_json.lock().await = Some(open_orders);
    if let Some(fixture) = positions_fixture {
        *state.futures_open_positions_json.lock().await = Some(load_test_data(fixture));
    }

    if history_row {
        // A zero-quantity placement would read as filled were it reported from history
        *state.futures_order_history_json.lock().await =
            Some(futures_order_history_json(&[futures_history_element(
                "OrderPlaced",
                "e1",
                "V-TRIGGER",
                "PI_XBTUSD",
                "0",
                "0",
                1_680_877_245_500,
            )]));
    }

    let result = client.generate_mass_status(None).await;

    match expected {
        UnsizedTrigger::Skipped => {
            let mass_status = result.unwrap().expect("mass status available");
            assert!(
                !mass_status
                    .order_reports()
                    .contains_key(&VenueOrderId::from("V-TRIGGER"))
            );
            assert!(!mass_status.reports_complete());
        }
        UnsizedTrigger::SizedAt(quantity) => {
            let mass_status = result.unwrap().expect("mass status available");
            let order_reports = mass_status.order_reports();
            let report = order_reports
                .get(&VenueOrderId::from("V-TRIGGER"))
                .expect("the sized trigger is reported");
            assert_eq!(
                (
                    report.quantity,
                    report.order_type,
                    report.trigger_price.map(|price| price.as_decimal()),
                ),
                (Quantity::from(quantity), order_type, Some(dec!(30000))),
            );
        }
        UnsizedTrigger::FailsTheRead => {
            let error =
                result.expect_err("an unsized trigger with no positions read fails the read");
            assert!(
                format!("{error:#}").contains(
                    "OpenOrders: futures order V-TRIGGER lists no unfilled size and the open \
                     positions read failed"
                ),
                "{error:#}"
            );
        }
    }
}

/// Out of scope, an unresolvable position is skipped: a scoped read only reports its own
/// instrument.
#[rstest]
#[tokio::test]
async fn test_futures_scoped_position_read_skips_an_unresolved_row_of_another_symbol() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_positions_json.lock().await = Some(load_test_data(
        "http_futures_open_positions_scoped_unresolved.json",
    ));

    let reports = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("a scoped read ignores rows of other symbols, resolvable or not");

    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("PI_XBTUSD.KRAKEN")
    );
}

/// An in-scope position that cannot be parsed fails the read, as on the spot client; dropped, it
/// would read to reconciliation as a position the venue does not hold.
#[rstest]
#[tokio::test]
async fn test_futures_position_read_fails_on_an_unparsable_position() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_positions_json.lock().await = Some(load_test_data(
        "http_futures_open_positions_negative_size.json",
    ));

    let error = client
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
        .expect_err("an in-scope position that cannot be parsed must fail the read");

    assert!(
        error
            .to_string()
            .contains("OpenPositions: failed to parse futures position PI_XBTUSD"),
        "unexpected error: {error}"
    );
}

/// One order history element in the documented shape, with `lastUpdateTimestamp` at `ts_ms`.
fn futures_history_element(
    kind: &str,
    uid: &str,
    order_uid: &str,
    tradeable: &str,
    quantity: &str,
    filled: &str,
    ts_ms: i64,
) -> String {
    futures_history_element_sided(
        kind, uid, order_uid, tradeable, "Buy", quantity, filled, ts_ms,
    )
}

/// As [`futures_history_element`], for an order in `direction` (`Buy` or `Sell`).
#[expect(clippy::too_many_arguments)]
fn futures_history_element_sided(
    kind: &str,
    uid: &str,
    order_uid: &str,
    tradeable: &str,
    direction: &str,
    quantity: &str,
    filled: &str,
    ts_ms: i64,
) -> String {
    let order = format!(
        r#"{{"uid":"{order_uid}","accountUid":"acc","tradeable":"{tradeable}","direction":"{direction}","quantity":"{quantity}","filled":"{filled}","timestamp":1680876930250,"limitPrice":"27500.5","orderType":"Limit","clientId":"","reduceOnly":false,"lastUpdateTimestamp":{ts_ms}}}"#
    );

    let payload = match kind {
        "OrderUpdated" => format!(r#"{{"newOrder":{order}}}"#),
        _ => format!(r#"{{"order":{order}}}"#),
    };

    format!(r#"{{"uid":"{uid}","timestamp":{ts_ms},"event":{{"{kind}":{payload}}}}}"#)
}

fn futures_order_history_json(elements: &[String]) -> String {
    format!(
        r#"{{"accountUid":"acc","len":{},"elements":[{}],"serverTime":"2023-04-07T16:30:45.678Z"}}"#,
        elements.len(),
        elements.join(",")
    )
}

/// As [`futures_order_history_json`], for a page that hands back a continuation token.
fn futures_order_history_json_with_token(elements: &[String]) -> String {
    format!(
        r#"{{"accountUid":"acc","len":{},"elements":[{}],"serverTime":"2023-04-07T16:30:45.678Z","continuationToken":"c2ltYjE3OA=="}}"#,
        elements.len(),
        elements.join(",")
    )
}

fn history_orders_cmd() -> GenerateOrderStatusReports {
    GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false, // open_only=false, so the history read runs alongside the open-order read
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

/// A history row names the contract as the venue spells it, which can differ in case from the
/// listing, so the row resolves to the listed instrument either way.
#[rstest]
#[case::mixed_case_listing("PF_AAPLxUSD", "PF_AAPLxUSD.KRAKEN")]
#[case::lowercase_row("pi_xbtusd", "PI_XBTUSD.KRAKEN")]
#[tokio::test]
async fn test_futures_order_status_reports_resolve_the_history_tradeable(
    #[case] tradeable: &str,
    #[case] expected: &str,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await =
        Some(futures_order_history_json(&[futures_history_element(
            "OrderPlaced",
            "e1",
            "H-CASE-1",
            tradeable,
            "2",
            "0",
            1_680_877_245_500,
        )]));

    let reports = client
        .generate_order_status_reports(&history_orders_cmd())
        .await
        .unwrap();

    assert_eq!(reports.len(), 1, "the row must resolve: {reports:?}");
    assert_eq!(reports[0].instrument_id, InstrumentId::from(expected));
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("H-CASE-1"));
}

/// The history lists every lifecycle event of an order, and each report reconciles against the
/// same cached state, so the read hands back one report per order: the latest state.
#[rstest]
#[tokio::test]
async fn test_futures_order_status_reports_fold_history_events_per_order() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element(
            "OrderPlaced",
            "e1",
            "H-FOLD-1",
            "PI_XBTUSD",
            "2",
            "0",
            1_680_877_245_500,
        ),
        futures_history_element(
            "OrderUpdated",
            "e2",
            "H-FOLD-1",
            "PI_XBTUSD",
            "3",
            "0",
            1_680_877_245_600,
        ),
        futures_history_element(
            "OrderUpdated",
            "e3",
            "H-FOLD-1",
            "PI_XBTUSD",
            "3",
            "2",
            1_680_877_245_700,
        ),
    ]));

    let reports = client
        .generate_order_status_reports(&history_orders_cmd())
        .await
        .unwrap();

    assert_eq!(reports.len(), 1, "one report per order: {reports:?}");
    let report = &reports[0];
    assert_eq!(report.venue_order_id, VenueOrderId::from("H-FOLD-1"));
    assert_eq!(report.quantity, Quantity::from("3"));
    assert_eq!(report.filled_qty, Quantity::from("2"));
    assert_eq!(report.ts_last, UnixNanos::from(1_680_877_245_700_000_000));
}

/// An order the venue still lists as open is reported from that snapshot alone; its history
/// rows describe earlier states and must not reach reconciliation beside it.
#[rstest]
#[tokio::test]
async fn test_futures_order_status_reports_keep_the_open_snapshot_over_history() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-OPEN-1", "PI_XBTUSD"));
    *state.futures_order_history_json.lock().await =
        Some(futures_order_history_json(&[futures_history_element(
            "OrderPlaced",
            "e1",
            "V-OPEN-1",
            "PI_XBTUSD",
            "1000",
            "500",
            1_680_877_245_500,
        )]));

    let reports = client
        .generate_order_status_reports(&history_orders_cmd())
        .await
        .unwrap();

    assert_eq!(
        reports.len(),
        1,
        "one report for the open order: {reports:?}"
    );
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("V-OPEN-1"));
    assert_eq!(
        reports[0].filled_qty,
        Quantity::from("0"),
        "the open snapshot is the current evidence"
    );
}

/// A fills page of `PI_XBTUSD` buys, each given as `(fill_id, order_id, size, price)`.
fn futures_fills_json(fills: &[(&str, &str, &str, &str)]) -> String {
    let fills: Vec<String> = fills
        .iter()
        .map(|(fill_id, order_id, size, price)| {
            format!(
                r#"{{"fill_id":"{fill_id}","symbol":"PI_XBTUSD","side":"buy","order_id":"{order_id}","fillTime":"2023-04-07T15:20:45.500Z","size":{size},"price":{price},"fillType":"taker","fee_paid":0.0,"fee_currency":"USD"}}"#
            )
        })
        .collect();

    format!(r#"{{"result":"success","fills":[{}]}}"#, fills.join(","))
}

/// A fully filled history row for a 1,000-contract buy, limit or market.
fn filled_history_json(order_uid: &str, order_type: &str) -> String {
    futures_order_history_json(&[futures_history_element(
        "OrderUpdated",
        "e1",
        order_uid,
        "PI_XBTUSD",
        "1000",
        "1000",
        1_680_877_245_500,
    )
    .replace(
        r#""orderType":"Limit""#,
        &format!(r#""orderType":"{order_type}""#),
    )])
}

/// The two reads that reach the order history.
#[derive(Clone, Copy, Debug)]
enum HistoryRead {
    SingleOrder,
    Bulk,
}

/// Reads the report for `venue_order_id` through `read`.
async fn read_history_report(
    client: &KrakenFuturesExecutionClient,
    read: HistoryRead,
    venue_order_id: &str,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let venue_order_id = VenueOrderId::from(venue_order_id);

    match read {
        HistoryRead::SingleOrder => {
            client
                .generate_order_status_report(&GenerateOrderStatusReport::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    Some(test_instrument_id()),
                    None,
                    Some(venue_order_id),
                    None,
                    None,
                    None,
                ))
                .await
        }
        HistoryRead::Bulk => client
            .generate_order_status_reports(&history_orders_cmd())
            .await
            .map(|reports| {
                reports
                    .into_iter()
                    .find(|report| report.venue_order_id == venue_order_id)
            }),
    }
}

/// A terminal history row carries no average price, so both reads price it as the
/// quantity-weighted average of the order's fills, not at its limit price. A market order has no
/// limit price, so its fills are its only price.
#[rstest]
#[case::filled_single_order(HistoryRead::SingleOrder, "Limit", Some("27500.5"))]
#[case::filled_bulk(HistoryRead::Bulk, "Limit", Some("27500.5"))]
#[case::market_single_order(HistoryRead::SingleOrder, "Market", None)]
#[case::market_bulk(HistoryRead::Bulk, "Market", None)]
#[tokio::test]
async fn test_futures_history_filled_report_is_priced_from_its_fills(
    #[case] read: HistoryRead,
    #[case] order_type: &str,
    #[case] expected_price: Option<&str>,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await =
        Some(filled_history_json("H-FILLED-1", order_type));
    *state.fills_response.lock().await = Some(futures_fills_json(&[
        ("f-1", "H-FILLED-1", "600", "27000.0"),
        ("f-2", "H-FILLED-1", "400", "27100.5"),
        ("f-other", "H-OTHER-1", "5", "1.0"),
    ]));

    let report = read_history_report(&client, read, "H-FILLED-1")
        .await
        .unwrap()
        .expect("the filled history row is reported");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1000"));
    assert_eq!(report.price, expected_price.map(Price::from));
    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("27040.2").unwrap()),
        "(600 x 27000.0 + 400 x 27100.5) / 1000"
    );
}

/// The same pricing holds for a canceled row with an executed quantity, which is terminal too.
#[rstest]
#[case::single_order(HistoryRead::SingleOrder)]
#[case::bulk(HistoryRead::Bulk)]
#[tokio::test]
async fn test_futures_history_canceled_partial_report_is_priced_from_its_fills(
    #[case] read: HistoryRead,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await =
        Some(futures_order_history_json(&[futures_history_element(
            "OrderCancelled",
            "e1",
            "H-CANCELED-1",
            "PI_XBTUSD",
            "1000",
            "600",
            1_680_877_245_500,
        )]));
    *state.fills_response.lock().await = Some(futures_fills_json(&[
        ("f-1", "H-CANCELED-1", "200", "27000.0"),
        ("f-2", "H-CANCELED-1", "400", "27100.5"),
    ]));

    let report = read_history_report(&client, read, "H-CANCELED-1")
        .await
        .unwrap()
        .expect("the canceled history row is reported");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.filled_qty, Quantity::from("600"));
    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("27067").unwrap()),
        "(200 x 27000.0 + 400 x 27100.5) / 600"
    );
}

/// A terminal history row whose fills do not cover its filled quantity is deferred: the
/// single-order query fails so the engine retries it, and the bulk read leaves the order out, so
/// the engine counts it missing and resolves it through the single-order query.
#[rstest]
#[case::single_order(HistoryRead::SingleOrder)]
#[case::bulk(HistoryRead::Bulk)]
#[tokio::test]
async fn test_futures_history_filled_report_short_of_fills_is_deferred(#[case] read: HistoryRead) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await =
        Some(filled_history_json("H-SHORT-1", "Limit"));
    *state.fills_response.lock().await = Some(futures_fills_json(&[(
        "f-1",
        "H-SHORT-1",
        "600",
        "27000.0",
    )]));

    let result = read_history_report(&client, read, "H-SHORT-1").await;

    match read {
        HistoryRead::SingleOrder => {
            let error = result.expect_err("400 contracts are unpriced, so the query must fail");
            assert!(
                error
                    .to_string()
                    .contains("fills covering 600 of 1000; deferring"),
                "unexpected error: {error}"
            );
        }
        HistoryRead::Bulk => assert_eq!(
            result.expect("the bulk read succeeds without the order"),
            None,
            "the unpriced order must be left out of the bulk response"
        ),
    }
}

/// A failed fills read leaves a terminal history row unpriced: the single-order query fails, and
/// the bulk read withholds that order while still reporting the others.
#[rstest]
#[tokio::test]
async fn test_futures_history_filled_report_is_withheld_when_the_fills_read_fails() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element(
            "OrderUpdated",
            "e2",
            "H-NOFILLS-1",
            "PI_XBTUSD",
            "1000",
            "1000",
            1_680_877_245_600,
        ),
        futures_history_element(
            "OrderPlaced",
            "e1",
            "H-RESTING-1",
            "PI_XBTUSD",
            "500",
            "0",
            1_680_877_245_500,
        ),
    ]));
    *state.fills_response.lock().await =
        Some(r#"{"result":"error","error":"apiLimitExceeded"}"#.to_string());

    let error = read_history_report(&client, HistoryRead::SingleOrder, "H-NOFILLS-1")
        .await
        .expect_err("an unpriced terminal row must not be reported");
    assert!(
        error.to_string().contains("Failed to get fills"),
        "unexpected error: {error}"
    );

    let reports = client
        .generate_order_status_reports(&history_orders_cmd())
        .await
        .unwrap();
    assert_eq!(
        reports
            .iter()
            .map(|report| report.venue_order_id.as_str())
            .collect::<Vec<_>>(),
        vec!["H-RESTING-1"],
        "the unpriced order is withheld and the rest of the read survives"
    );
}

/// Caches a 1,000-contract limit buy with venue order ID `venue_order_id` holding `fills`, each
/// given as `(trade_id, qty, price)`.
fn cache_order_with_fills(
    cache: &Rc<RefCell<Cache>>,
    venue_order_id: &str,
    fills: &[(&str, &str, &str)],
) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(test_instrument_id())
        .client_order_id(ClientOrderId::new(format!("O-{venue_order_id}")))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1000"))
        .price(Price::from("27500.5"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    mark_cached_order_submitted(cache, &order);
    set_venue_order_id_on_cached_order(cache, &order, venue_order_id);

    for (trade_id, qty, price) in fills {
        let filled = OrderFilled::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from(venue_order_id),
            test_account_id(),
            TradeId::from(*trade_id),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from(*qty),
            Price::from(*price),
            Currency::USD(),
            LiquiditySide::Taker,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
            None,
            None,
            None,
        );

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(filled))
            .unwrap();
    }
}

/// An execution the engine inferred carries a synthetic trade ID, so it is not matched to the
/// venue fill it stands for; the venue's fills, covering the order on their own, price the report
/// instead of being added to it.
#[rstest]
#[case::single_order(HistoryRead::SingleOrder)]
#[case::bulk(HistoryRead::Bulk)]
#[tokio::test]
async fn test_futures_history_filled_report_does_not_count_an_inferred_fill_twice(
    #[case] read: HistoryRead,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    cache_order_with_fills(&cache, "H-INFERRED-1", &[("inferred-1", "600", "27500.5")]);
    *state.futures_order_history_json.lock().await =
        Some(filled_history_json("H-INFERRED-1", "Limit"));
    *state.fills_response.lock().await = Some(futures_fills_json(&[
        ("f-1", "H-INFERRED-1", "600", "27000.0"),
        ("f-2", "H-INFERRED-1", "400", "27100.5"),
    ]));

    let report = read_history_report(&client, read, "H-INFERRED-1")
        .await
        .unwrap()
        .expect("the venue's fills cover the order");

    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("27040.2").unwrap()),
        "(600 x 27000.0 + 400 x 27100.5) / 1000, without the inferred fill"
    );
}

/// A cached order whose recorded executions cover the report prices it, so the read succeeds even
/// when the fills read fails.
#[rstest]
#[case::single_order(HistoryRead::SingleOrder)]
#[case::bulk(HistoryRead::Bulk)]
#[tokio::test]
async fn test_futures_history_filled_report_is_priced_from_a_covering_cached_order(
    #[case] read: HistoryRead,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    cache_order_with_fills(
        &cache,
        "H-COVERED-1",
        &[("f-1", "600", "27000.0"), ("f-2", "400", "27100.5")],
    );
    *state.futures_order_history_json.lock().await =
        Some(filled_history_json("H-COVERED-1", "Limit"));
    *state.fills_response.lock().await =
        Some(r#"{"result":"error","error":"apiLimitExceeded"}"#.to_string());

    let report = read_history_report(&client, read, "H-COVERED-1")
        .await
        .unwrap()
        .expect("the cached order covers the report");

    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("27040.2").unwrap())
    );
}

/// Fills a cached order has recorded count toward coverage at their recorded price, and once
/// each, so an execution that has left the single fills page still prices the report.
#[rstest]
#[case::single_order_first_fill_off_page(HistoryRead::SingleOrder, false)]
#[case::single_order_first_fill_on_page(HistoryRead::SingleOrder, true)]
#[case::bulk_first_fill_off_page(HistoryRead::Bulk, false)]
#[case::bulk_first_fill_on_page(HistoryRead::Bulk, true)]
#[tokio::test]
async fn test_futures_history_filled_report_counts_the_cached_order_fills(
    #[case] read: HistoryRead,
    #[case] first_fill_on_page: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(test_instrument_id())
        .client_order_id(ClientOrderId::new("O-CACHED-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1000"))
        .price(Price::from("27500.5"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    mark_cached_order_submitted(&cache, &order);
    set_venue_order_id_on_cached_order(&cache, &order, "H-CACHED-1");

    let filled = OrderFilled::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from("H-CACHED-1"),
        test_account_id(),
        TradeId::from("f-1"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("600"),
        Price::from("27000.0"),
        Currency::USD(),
        LiquiditySide::Taker,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(filled))
        .unwrap();

    let mut fills = vec![("f-2", "H-CACHED-1", "400", "27100.5")];
    if first_fill_on_page {
        fills.insert(0, ("f-1", "H-CACHED-1", "600", "27000.0"));
    }

    *state.futures_order_history_json.lock().await =
        Some(filled_history_json("H-CACHED-1", "Limit"));
    *state.fills_response.lock().await = Some(futures_fills_json(&fills));

    let report = read_history_report(&client, read, "H-CACHED-1")
        .await
        .unwrap()
        .expect("the cached fills complete the coverage");

    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("27040.2").unwrap()),
        "(600 x 27000.0 + 400 x 27100.5) / 1000"
    );
}

/// A fills page of `PI_XBTUSD` fills stamped a second ago, inside any lookback, each given as
/// `(fill_id, order_id, side, size, price)`.
fn futures_recent_fills_json(fills: &[(&str, &str, &str, &str, &str)]) -> String {
    let fill_time = jiff::Timestamp::now() - jiff::Span::new().seconds(1);

    let fills: Vec<String> = fills
        .iter()
        .map(|(fill_id, order_id, side, size, price)| {
            format!(
                r#"{{"fill_id":"{fill_id}","symbol":"PI_XBTUSD","side":"{side}","order_id":"{order_id}","fillTime":"{fill_time}","size":{size},"price":{price},"fillType":"taker","fee_paid":0.0,"fee_currency":"USD"}}"#
            )
        })
        .collect();

    format!(r#"{{"result":"success","fills":[{}]}}"#, fills.join(","))
}

/// A history page holding one fully filled 1,000-contract `PI_XBTUSD` buy.
fn executed_history_json(order_uid: &str) -> String {
    futures_order_history_json(&[futures_history_element(
        "OrderUpdated",
        "e1",
        order_uid,
        "PI_XBTUSD",
        "1000",
        "1000",
        1_680_877_245_500,
    )])
}

/// Startup mass status reads the order history, and a terminal history order whose fills cover
/// its filled quantity is kept, priced from those fills rather than at its 27500.5 limit.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_executed_history_order_with_a_fill() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-EXEC"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-exec", "F-EXEC", "buy", "1000", "49000.0",
    )]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    let report = snapshot
        .order_reports()
        .get(&VenueOrderId::from("F-EXEC"))
        .cloned()
        .expect("a covered execution must be kept");
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("49000").unwrap())
    );
    assert!(snapshot.reports_complete());
}

/// A terminal history order with no fill on the page is withheld and leaves the set incomplete:
/// unpriced, reconciliation would infer the execution at the order's limit price.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_withholds_an_execution_with_no_fill() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-EXEC"));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-EXEC")),
        "an execution with no covering fill must be withheld, not priced at the limit"
    );
    assert!(
        !snapshot.reports_complete(),
        "withholding a report leaves the set incomplete"
    );
}

/// Fills must cover the whole filled quantity, not merely exist, and an uncached order's fills go
/// with its withheld report.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_withholds_a_partially_covered_execution() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-PART"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-part-1", "F-PART", "buy", "400", "49000.0",
    )]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-PART")),
        "a partially covered execution must be withheld, not priced at the limit"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 0, "a withheld uncached order's fills go with it");
    assert!(
        !snapshot.reports_complete(),
        "withholding a report leaves the set incomplete"
    );
}

/// Coverage is exact: fills that exceed the order's executed quantity do not price it, and the
/// report is withheld.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_withholds_an_execution_its_fills_over_cover() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-OVER"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[
        ("f-over-1", "F-OVER", "buy", "1000", "49000.0"),
        ("f-over-2", "F-OVER", "buy", "200", "49100.0"),
    ]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-OVER")),
        "fills of 1200 do not price a 1000 execution"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 0, "a withheld uncached order's fills go with it");
    assert!(!snapshot.reports_complete());
}

/// Coverage can be reached across several fills, priced at their quantity-weighted average.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_an_execution_covered_across_two_fills() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-PART"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[
        ("f-part-1", "F-PART", "buy", "400", "49000.0"),
        ("f-part-2", "F-PART", "buy", "600", "49100.0"),
    ]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    let report = snapshot
        .order_reports()
        .get(&VenueOrderId::from("F-PART"))
        .cloned()
        .expect("fills summing to the filled quantity must keep the report");
    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("49060").unwrap()),
        "(400 x 49000.0 + 600 x 49100.0) / 1000"
    );
    assert!(snapshot.reports_complete());
}

/// A canceled order with an executed quantity is terminal, so it is withheld the same way when
/// nothing covers that quantity.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_withholds_a_canceled_partial_with_no_fill() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await =
        Some(futures_order_history_json(&[futures_history_element(
            "OrderCancelled",
            "e1",
            "F-CANCEL",
            "PI_XBTUSD",
            "1000",
            "400",
            1_680_877_245_500,
        )]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-CANCEL")),
        "a canceled order with an uncovered partial must be withheld"
    );
    assert!(!snapshot.reports_complete());
}

/// An open partially filled order is kept with no fill: the venue still lists it, and dropping it
/// would let reconciliation resolve it as missing.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_an_open_partial_with_no_fill() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(
        r#"{"result":"success","openOrders":[{"order_id":"F-OPEN","symbol":"PI_XBTUSD","side":"buy","orderType":"lmt","limitPrice":27500.5,"unfilledSize":600.0,"receivedTime":"2023-04-07T14:15:30.250Z","status":"partiallyFilled","filledSize":400.0,"reduceOnly":false,"lastUpdateTime":"2023-04-07T14:15:30.250Z"}]}"#
            .to_string(),
    );

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-OPEN")),
        "an open partially filled order must be kept"
    );
    assert!(snapshot.reports_complete());
}

/// A cached order's recorded fills count toward coverage, so with 600 of 1,000 contracts recorded
/// the final 400 on the page keep the report and reach reconciliation at their real price.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_cached_partial_order_covered_by_remaining_fills() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    cache_order_with_fills(&cache, "F-PART", &[("f-part-recorded", "600", "49000.0")]);
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-PART"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-part-remaining",
        "F-PART",
        "buy",
        "400",
        "49100.0",
    )]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    let report = snapshot
        .order_reports()
        .get(&VenueOrderId::from("F-PART"))
        .cloned()
        .expect("the cached order covers the rest, so the report must be kept");
    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("49040").unwrap()),
        "(600 x 49000.0 + 400 x 49100.0) / 1000"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(
        fills, 1,
        "the remaining execution must reach reconciliation"
    );
    assert!(snapshot.reports_complete());
}

/// A cached order's page fills stay when its report is withheld: the engine reconciles priced
/// fills against the cached order without a report. With 200 of 1,000 recorded and 400 on the
/// page, 400 contracts are unpriced, so only the report goes.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_cached_order_fills_when_its_report_is_withheld() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    cache_order_with_fills(&cache, "F-INC", &[("f-inc-recorded", "200", "49000.0")]);
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-INC"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-inc-on-page",
        "F-INC",
        "buy",
        "400",
        "49100.0",
    )]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-INC")),
        "400 contracts are unpriced, so the report must be withheld"
    );
    let fill_reports = snapshot.fill_reports();
    let fills: Vec<_> = fill_reports.values().flatten().collect();
    assert_eq!(
        fills.len(),
        1,
        "the priced fill stays for the cached order: {fills:?}"
    );
    assert_eq!(fills[0].venue_order_id, VenueOrderId::from("F-INC"));
    assert_eq!(fills[0].trade_id, TradeId::from("f-inc-on-page"));
    assert!(!snapshot.reports_complete());
}

/// A history page holding a filled round trip on `PI_XBTUSD`: a 1,000-contract buy opened a long
/// and a 1,000-contract sell closed it.
fn flat_round_trip_history_json() -> String {
    futures_order_history_json(&[
        futures_history_element_sided(
            "OrderUpdated",
            "e2",
            "F-FLAT-CLOSE",
            "PI_XBTUSD",
            "Sell",
            "1000",
            "1000",
            1_680_879_600_000,
        ),
        futures_history_element_sided(
            "OrderUpdated",
            "e1",
            "F-FLAT-OPEN",
            "PI_XBTUSD",
            "Buy",
            "1000",
            "1000",
            1_680_876_000_000,
        ),
    ])
}

/// On an instrument the venue reports flat, an unbounded read keeps no terminal order whose fills
/// would open a position: with the opening fill off the fills page, neither side of the round
/// trip nor its fills reach reconciliation, and the set is incomplete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_withholds_a_closing_order_on_a_flat_instrument_when_the_open_is_off_page()
 {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(flat_round_trip_history_json());
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-flat-close",
        "F-FLAT-CLOSE",
        "sell",
        "1000",
        "50000.0",
    )]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        snapshot.order_reports().is_empty(),
        "neither side of the round trip may reach reconciliation: {:?}",
        snapshot.order_reports().keys().collect::<Vec<_>>()
    );
    assert!(snapshot.fill_reports().values().all(Vec::is_empty));
    assert!(!snapshot.reports_complete());
}

/// An uncached order the read withholds for an unreadable newest row takes its page fills with it,
/// since with no order the engine would only count them against a synthetic opening; a cached
/// order keeps them, since the engine reconciles them against it, and so does an order the
/// unreadable row is too old to withhold. A sibling keeps its report and fills either way, and the
/// set is incomplete.
#[rstest]
#[case::uncached(false, 1_680_877_245_500, false, false)]
#[case::cached(true, 1_680_877_245_500, false, true)]
#[case::uncached_reported_from_a_newer_state(false, 1_680_877_244_000, true, true)]
#[tokio::test]
async fn test_futures_mass_status_withholds_the_fills_of_an_uncached_order_the_read_withholds(
    #[case] order_cached: bool,
    #[case] unreadable_ms: i64,
    #[case] expected_report: bool,
    #[case] expected_fills_kept: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    if order_cached {
        let placed = UnixNanos::from(FUTURES_LOOKUP_ORDER_MS as u64 * 1_000_000);
        let order = add_futures_limit_order_created_at(
            &cache,
            ClientOrderId::new("futures-withheld-1"),
            test_instrument_id(),
            OrderSide::Buy,
            test_strategy_id(),
            placed,
        );
        accept_cached_order_at(&cache, &order, "V-WITHHELD", placed);
    }

    *state.futures_open_positions_json.lock().await =
        Some(futures_open_positions_json("PI_XBTUSD"));
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element(
            "OrderCancelled",
            "e3",
            "V-WITHHELD",
            "PI_XBTUSD",
            "oops",
            "0",
            unreadable_ms,
        ),
        futures_history_element(
            "OrderPlaced",
            "e2",
            "V-WITHHELD",
            "PI_XBTUSD",
            "1000",
            "0",
            1_680_877_245_000,
        ),
        futures_history_element(
            "OrderPlaced",
            "e1",
            "V-SIBLING",
            "PI_XBTUSD",
            "1000",
            "0",
            1_680_877_245_000,
        ),
    ]));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[
        ("f-withheld", "V-WITHHELD", "buy", "500", "49000.0"),
        ("f-sibling", "V-SIBLING", "buy", "500", "49000.0"),
    ]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("V-SIBLING"))
    );
    assert_eq!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("V-WITHHELD")),
        expected_report
    );
    assert!(
        snapshot
            .fill_reports()
            .contains_key(&VenueOrderId::from("V-SIBLING"))
    );
    assert_eq!(
        snapshot
            .fill_reports()
            .contains_key(&VenueOrderId::from("V-WITHHELD")),
        expected_fills_kept
    );
    assert!(!snapshot.reports_complete());
}

/// A fill of a withheld order that echoes a cached order stays although the cache does not index
/// the venue order yet, since the engine applies it to that order by its client order ID.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_a_withheld_order_fill_echoing_a_cached_order() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_futures_limit_order_created_at(
        &cache,
        ClientOrderId::new(LONG_CLIENT_ORDER_ID),
        test_instrument_id(),
        OrderSide::Buy,
        test_strategy_id(),
        UnixNanos::default(),
    );
    mark_cached_order_submitted(&cache, &order);
    *state.futures_open_positions_json.lock().await =
        Some(futures_open_positions_json("PI_XBTUSD"));
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element(
            "OrderCancelled",
            "e2",
            "V-WITHHELD",
            "PI_XBTUSD",
            "oops",
            "0",
            1_680_877_245_500,
        ),
        futures_history_element(
            "OrderPlaced",
            "e1",
            "V-WITHHELD",
            "PI_XBTUSD",
            "1000",
            "0",
            1_680_877_245_000,
        ),
    ]));
    *state.fills_response.lock().await = Some(recent_fills_body(&[(
        "f-withheld",
        "V-WITHHELD",
        LONG_CLIENT_ORDER_ID,
    )]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        !snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("V-WITHHELD"))
    );
    assert!(
        snapshot
            .fill_reports()
            .contains_key(&VenueOrderId::from("V-WITHHELD"))
    );
}

/// A round trip whose fills are all on the page nets to zero on the flat instrument and is kept.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_a_flat_round_trip_whose_fills_net_to_zero() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(flat_round_trip_history_json());
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[
        ("f-flat-open", "F-FLAT-OPEN", "buy", "1000", "49000.0"),
        ("f-flat-close", "F-FLAT-CLOSE", "sell", "1000", "50000.0"),
    ]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert_eq!(
        snapshot.order_reports().len(),
        2,
        "{:?}",
        snapshot.order_reports()
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 2);
    assert!(snapshot.reports_complete());
}

/// A closing order its own fill covers exactly, whose opening order is on neither page, is
/// withheld with that fill on a flat instrument, and the flat rule marks the set incomplete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_withholds_a_lone_closing_order_on_a_flat_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element_sided(
            "OrderUpdated",
            "e2",
            "F-FLAT-CLOSE",
            "PI_XBTUSD",
            "Sell",
            "1000",
            "1000",
            1_680_879_600_000,
        ),
    ]));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-flat-close",
        "F-FLAT-CLOSE",
        "sell",
        "1000",
        "50000.0",
    )]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        snapshot.order_reports().is_empty(),
        "the closing order must not reach reconciliation: {:?}",
        snapshot.order_reports().keys().collect::<Vec<_>>()
    );
    assert!(snapshot.fill_reports().values().all(Vec::is_empty));
    assert!(!snapshot.reports_complete());
}

/// An open `PI_XBTUSD` buy of 1,000 contracts with 500 of them executed.
fn futures_half_filled_open_order_json(order_id: &str) -> String {
    format!(
        r#"{{"result":"success","openOrders":[{{"order_id":"{order_id}","symbol":"PI_XBTUSD","side":"buy","orderType":"lmt","limitPrice":27500.5,"unfilledSize":500.0,"receivedTime":"2023-04-07T14:15:30.250Z","status":"partiallyFilled","filledSize":500.0,"reduceOnly":false,"lastUpdateTime":"2023-04-07T14:15:30.250Z"}}]}}"#
    )
}

/// On a flat instrument, the fills of an open order the cache does not hold count toward the net,
/// so a terminal order whose fill offsets them stays with both fills and the set stays complete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_nets_an_open_order_fill_against_a_terminal_one_on_a_flat_instrument()
 {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_half_filled_open_order_json("F-FLAT-O1"));
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element_sided(
            "OrderUpdated",
            "e1",
            "F-FLAT-T1",
            "PI_XBTUSD",
            "Sell",
            "500",
            "500",
            1_680_879_600_000,
        ),
    ]));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[
        ("f-flat-o1", "F-FLAT-O1", "buy", "500", "49000.0"),
        ("f-flat-t1", "F-FLAT-T1", "sell", "500", "50000.0"),
    ]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    let order_ids: Vec<_> = snapshot.order_reports().keys().copied().collect();
    assert!(
        order_ids.contains(&VenueOrderId::from("F-FLAT-T1"))
            && order_ids.contains(&VenueOrderId::from("F-FLAT-O1")),
        "both orders must reach reconciliation: {order_ids:?}"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 2);
    assert!(snapshot.reports_complete());
}

/// When the fills on a flat instrument do not net to zero, the flat rule withholds the terminal
/// orders with their fills and keeps the open order with its fill, marking the set incomplete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_an_open_order_beside_a_withheld_terminal_one_on_a_flat_instrument()
 {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_half_filled_open_order_json("F-FLAT-O1"));
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element_sided(
            "OrderUpdated",
            "e1",
            "F-FLAT-T1",
            "PI_XBTUSD",
            "Sell",
            "1000",
            "1000",
            1_680_879_600_000,
        ),
    ]));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[
        ("f-flat-o1", "F-FLAT-O1", "buy", "500", "49000.0"),
        ("f-flat-t1", "F-FLAT-T1", "sell", "1000", "50000.0"),
    ]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    let order_ids: Vec<_> = snapshot.order_reports().keys().copied().collect();
    assert_eq!(
        order_ids,
        vec![VenueOrderId::from("F-FLAT-O1")],
        "the open order stays and the terminal one is withheld"
    );
    let fill_orders: Vec<_> = snapshot.fill_reports().keys().copied().collect();
    assert_eq!(fill_orders, vec![VenueOrderId::from("F-FLAT-O1")]);
    assert!(!snapshot.reports_complete());
}

/// An open order the cache does not hold keeps its fill on a flat instrument that has no terminal
/// order, since the flat rule withholds terminal orders only, and the set stays complete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_an_open_order_fill_on_a_flat_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_half_filled_open_order_json("F-FLAT-O1"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-flat-o1",
        "F-FLAT-O1",
        "buy",
        "500",
        "49000.0",
    )]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-FLAT-O1")),
        "an open order is not withheld by the flat rule"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 1);
    assert!(snapshot.reports_complete());
}

/// An instrument with a position report is left to that report, so the flat rule keeps the
/// closing order there.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_leaves_a_held_instrument_to_its_position_report() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(flat_round_trip_history_json());
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-flat-close",
        "F-FLAT-CLOSE",
        "sell",
        "1000",
        "50000.0",
    )]));
    *state.futures_open_positions_json.lock().await =
        Some(futures_open_positions_json("PI_XBTUSD"));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-FLAT-CLOSE")),
        "the position report governs a held instrument"
    );
    assert!(
        !snapshot.reports_complete(),
        "the opening order is still withheld for coverage"
    );
}

/// A cached order is left out of the flat rule, since its fills reconcile against the cached order
/// and its position: its terminal report and fills stay on an instrument the venue reports flat.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_leaves_a_cached_order_on_a_flat_instrument_to_the_engine() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    cache_order_with_fills(&cache, "F-CACHED", &[]);
    *state.futures_order_history_json.lock().await = Some(executed_history_json("F-CACHED"));
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-cached", "F-CACHED", "buy", "1000", "49000.0",
    )]));

    let snapshot = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-CACHED")),
        "a cached order is not withheld by the flat rule"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 1);
    assert!(snapshot.reports_complete());
}

/// With a bounded lookback the engine projects such orders onto order state only, so the flat
/// rule does not apply and the closing order is kept.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_keeps_the_closing_order_under_a_bounded_lookback() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_order_history_json.lock().await = Some(flat_round_trip_history_json());
    *state.fills_response.lock().await = Some(futures_recent_fills_json(&[(
        "f-flat-close",
        "F-FLAT-CLOSE",
        "sell",
        "1000",
        "50000.0",
    )]));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        snapshot
            .order_reports()
            .contains_key(&VenueOrderId::from("F-FLAT-CLOSE")),
        "a bounded read leaves the order-only projection to the engine"
    );
}

/// A history read the venue refuses, with HTTP 429 or an error body, degrades the mass status to
/// the open-only read rather than failing it: the open orders are reported, nothing from the
/// history is, and the set is incomplete.
#[rstest]
#[case::rate_limited(Some(StatusCode::TOO_MANY_REQUESTS), "rate limit exceeded")]
#[case::venue_error_body(None, r#"{"result":"error","error":"apiLimitExceeded"}"#)]
#[tokio::test]
async fn test_futures_mass_status_reads_open_orders_only_when_the_history_read_is_refused(
    #[case] status: Option<StatusCode>,
    #[case] body: &str,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-OPEN-1", "PI_XBTUSD"));
    *state.futures_order_history_json.lock().await = Some(body.to_string());
    *state.futures_order_history_status.lock().await = status;

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .expect("a refused history read must not fail the mass status")
        .unwrap();

    assert_eq!(
        snapshot.order_reports().keys().collect::<Vec<_>>(),
        vec![&VenueOrderId::from("V-OPEN-1")],
        "the open-only read supplies the open orders"
    );
    assert!(
        !snapshot.reports_complete(),
        "a mass status without its history is incomplete"
    );
}

/// A history read that faults rather than being refused fails the mass status, as a failed
/// open-order read does: an HTTP error status other than 429, including an authentication
/// status, and a body that cannot be parsed are not the venue declining the request.
#[rstest]
#[case::server_error(
    Some(StatusCode::INTERNAL_SERVER_ERROR),
    "history unavailable",
    "HTTP error 500"
)]
#[case::unauthorized(Some(StatusCode::UNAUTHORIZED), "invalid key", "Authentication error")]
#[case::malformed_body(
    None,
    r#"{"serverTime":"2023-04-07T16:30:45.678Z","elements":"nope"}"#,
    "Parse error"
)]
#[tokio::test]
async fn test_futures_mass_status_fails_when_the_history_read_faults(
    #[case] status: Option<StatusCode>,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-OPEN-1", "PI_XBTUSD"));
    *state.futures_order_history_json.lock().await = Some(body.to_string());
    *state.futures_order_history_status.lock().await = status;

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("a faulted history read must fail the mass status");

    let message = error.to_string();
    assert!(
        message.contains("get_order_events failed") && message.contains(expected),
        "unexpected error: {message}"
    );
}

/// A failed open-order read fails the mass status, including the open-only read that follows a
/// refused history read: a mass status without its open orders is not reported.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_fails_when_the_open_only_read_after_a_refusal_fails() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    state
        .futures_open_orders_sequence
        .lock()
        .await
        .push_back(futures_open_orders_json("V-OPEN-1", "PI_XBTUSD"));
    *state.futures_open_orders_json.lock().await =
        Some(r#"{"result":"error","error":"apiLimitExceeded"}"#.to_string());
    *state.futures_order_history_status.lock().await = Some(StatusCode::TOO_MANY_REQUESTS);

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("a mass status without open orders must fail");

    assert!(
        error
            .to_string()
            .contains("Failed to get open orders: apiLimitExceeded"),
        "unexpected error: {error}"
    );
}

/// A failed open-order read fails the mass status.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_fails_when_the_open_order_read_fails() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(r#"{"result":"error","error":"apiLimitExceeded"}"#.to_string());

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("a mass status without open orders must fail");

    assert!(
        error
            .to_string()
            .contains("Failed to get open orders: apiLimitExceeded"),
        "unexpected error: {error}"
    );
}

/// A scoped read rejects rows of another instrument the client holds, on both the open-order and
/// history reads. The spot-id case returns at the early guard, so this pins the per-row
/// comparison.
#[rstest]
#[tokio::test]
async fn test_futures_scoped_order_reads_reject_rows_of_another_held_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await = Some(futures_open_orders_json_rows(&[
        ("V-SCOPE-XBT-OPEN", "PI_XBTUSD"),
        ("V-SCOPE-ETH-OPEN", "PF_ETHUSD"),
    ]));
    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        futures_history_element(
            "OrderPlaced",
            "e1",
            "V-SCOPE-XBT-HIST",
            "PI_XBTUSD",
            "1000",
            "0",
            1_680_877_245_500,
        ),
        futures_history_element(
            "OrderPlaced",
            "e2",
            "V-SCOPE-ETH-HIST",
            "PF_ETHUSD",
            "1000",
            "0",
            1_680_877_245_500,
        ),
    ]));

    let scoped_cmd = |instrument_id: &str| {
        GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            Some(InstrumentId::from(instrument_id)),
            None,
            None,
            None,
            None,
            None,
        )
    };

    let eth = client
        .generate_order_status_reports(&scoped_cmd("PF_ETHUSD.KRAKEN"))
        .await
        .unwrap();
    let mut eth_ids: Vec<&str> = eth.iter().map(|r| r.venue_order_id.as_str()).collect();
    eth_ids.sort_unstable();
    assert_eq!(
        eth_ids,
        vec!["V-SCOPE-ETH-HIST", "V-SCOPE-ETH-OPEN"],
        "only the scoped instrument's rows, from both reads: {eth:?}"
    );
    assert!(
        eth.iter()
            .all(|r| r.instrument_id == InstrumentId::from("PF_ETHUSD.KRAKEN"))
    );

    let xbt = client
        .generate_order_status_reports(&scoped_cmd("PI_XBTUSD.KRAKEN"))
        .await
        .unwrap();
    let mut xbt_ids: Vec<&str> = xbt.iter().map(|r| r.venue_order_id.as_str()).collect();
    xbt_ids.sort_unstable();
    assert_eq!(xbt_ids, vec!["V-SCOPE-XBT-HIST", "V-SCOPE-XBT-OPEN"]);
}

/// A scoped futures position read must match the resolved instrument.
///
/// This read is the one that used to return every futures position for a spot ID, since spot and
/// futures instrument ids share the `KRAKEN` venue.
#[rstest]
#[tokio::test]
async fn test_futures_scoped_position_reports_match_the_resolved_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_positions_json.lock().await =
        Some(futures_open_positions_json("PI_XBTUSD"));

    let positions_cmd = |instrument_id: Option<InstrumentId>| {
        GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            instrument_id,
            None,
            None,
            None,
            None,
            None,
        )
    };

    // Control: scoped to the instrument that holds the position, it is returned.
    let scoped = client
        .generate_position_status_reports(&positions_cmd(Some(InstrumentId::from(
            "PI_XBTUSD.KRAKEN",
        ))))
        .await
        .unwrap();
    assert_eq!(
        scoped.len(),
        1,
        "the instrument's own position must be returned"
    );
    assert_eq!(
        scoped[0].instrument_id,
        InstrumentId::from("PI_XBTUSD.KRAKEN")
    );

    let absent = client
        .generate_position_status_reports(&positions_cmd(Some(InstrumentId::from(
            "BTC/USD.KRAKEN",
        ))))
        .await
        .unwrap();
    assert!(
        absent.is_empty(),
        "a spot id must match no futures position: {absent:?}"
    );
}

/// The same rule for the futures open-order read with `open_only=false`.
#[rstest]
#[tokio::test]
async fn test_futures_scoped_order_reports_match_the_resolved_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-SCOPED-001", "PI_XBTUSD"));

    let orders_cmd = |instrument_id: Option<InstrumentId>| {
        GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false, // open_only=false, so the history read runs alongside the open-order read
            instrument_id,
            None,
            None,
            None,
            None,
            None,
        )
    };

    // Control: scoped to the instrument that holds the order, it is returned.
    let scoped = client
        .generate_order_status_reports(&orders_cmd(Some(InstrumentId::from("PI_XBTUSD.KRAKEN"))))
        .await
        .unwrap();
    assert_eq!(
        scoped.len(),
        1,
        "the instrument's own order must be returned"
    );
    assert_eq!(
        scoped[0].instrument_id,
        InstrumentId::from("PI_XBTUSD.KRAKEN")
    );

    let absent = client
        .generate_order_status_reports(&orders_cmd(Some(InstrumentId::from("BTC/USD.KRAKEN"))))
        .await
        .unwrap();
    assert!(
        absent.is_empty(),
        "a spot id must match no futures order: {absent:?}"
    );
}

fn futures_fills_for_symbol(symbol: &str) -> String {
    let fill_time = jiff::Timestamp::now() - jiff::Span::new().seconds(1);
    format!(
        r#"{{"result":"success","fills":[{{"fill_id":"f-window-1","symbol":"{symbol}","side":"buy","order_id":"V-WINDOW","fillTime":"{fill_time}","size":1,"price":50000.5,"fillType":"taker","cli_ord_id":"futures-window-001","fee_paid":0.0,"fee_currency":"USD"}}]}}"#
    )
}

/// A scoped futures read must match the resolved instrument and hold for one not held.
///
/// Spot and futures instrument ids share the `KRAKEN` venue, so a spot id can reach the futures
/// client. It must match nothing rather than falling through and returning every instrument's rows.
#[rstest]
#[tokio::test]
async fn test_futures_scoped_fill_reports_match_the_resolved_instrument() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.fills_response.lock().await = Some(futures_fills_for_symbol("PI_XBTUSD"));

    let fills_cmd = |instrument_id: Option<InstrumentId>| {
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            instrument_id,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    // Control: unscoped, the fill is read. Without this the assertions below could pass because
    // the venue returned nothing.
    let control = client.generate_fill_reports(fills_cmd(None)).await.unwrap();
    assert_eq!(control.len(), 1);

    let scoped = client
        .generate_fill_reports(fills_cmd(Some(InstrumentId::from("PI_XBTUSD.KRAKEN"))))
        .await
        .unwrap();
    assert_eq!(
        scoped.len(),
        1,
        "the instrument's own fill must be returned"
    );

    let absent = client
        .generate_fill_reports(fills_cmd(Some(InstrumentId::from("BTC/USD.KRAKEN"))))
        .await
        .unwrap();
    assert!(
        absent.is_empty(),
        "a spot id must match nothing on the futures client: {absent:?}"
    );
}

/// A bounded futures mass status must declare the cutoff it applied.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_declares_lookback_window() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    *state.fills_response.lock().await = Some(futures_fills_for_symbol("PI_XBTUSD"));

    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        snapshot.lookback_start().is_some(),
        "a bounded mass status must record its cutoff"
    );
    assert!(snapshot.reports_complete());
}

/// An unresolved futures fill marks the bounded set incomplete.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_incomplete_when_historical_fill_unresolved() {
    let (client, _rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    // Control: the same fill on a listed symbol reports complete, so the flag below is driven by
    // the unresolved symbol rather than by the payload itself.
    *state.fills_response.lock().await = Some(futures_fills_for_symbol("PI_XBTUSD"));
    let control = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert!(control.reports_complete());
    let control_fills: usize = control.fill_reports().values().map(Vec::len).sum();
    assert_eq!(control_fills, 1);

    *state.fills_response.lock().await = Some(futures_fills_for_symbol("PI_NOTLISTED"));
    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot.reports_complete(),
        "an unresolved futures fill must mark the bounded set incomplete"
    );
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 0);
}

/// Mirrors `MAX_REPORT_PAGES` in the spot HTTP client, which is private to that crate.
const SPOT_REPORT_PAGE_CAP: usize = 500;

/// Report pagination must terminate even if the venue never returns an empty page.
///
/// The loops advance an offset until an empty page arrives. Without a cap, a venue that kept
/// returning a non-empty page would leave a startup reconciliation read spinning, which is worse
/// than failing it.
#[rstest]
#[tokio::test]
async fn test_spot_fill_pagination_stops_at_the_cap_and_reports_incomplete() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_unthrottled_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    // Control: the same page served once terminates on the empty page and reports complete.
    *state.trades_history_json.lock().await = Some(spot_trades_json(&["XBTUSDT"]));
    let control = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert!(control.reports_complete());
    let control_fills: usize = control.fill_reports().values().map(Vec::len).sum();
    assert_eq!(control_fills, 1);

    let control_requests = state.trades_history_request_count.load(Ordering::Relaxed);

    // The same page on every request. The read must still return, and must not claim completeness.
    state.trades_history_repeat.store(true, Ordering::Relaxed);
    *state.trades_history_json.lock().await = Some(spot_trades_json(&["XBTUSDT"]));

    let snapshot = tokio::time::timeout(
        Duration::from_secs(120),
        client.generate_mass_status(Some(60)),
    )
    .await
    .expect("a paginated read must terminate when the venue never returns an empty page")
    .unwrap()
    .unwrap();

    assert!(
        !snapshot.reports_complete(),
        "a read cut short by the page cap must not report as complete"
    );

    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert!(
        fills > control_fills,
        "the capped read should return the pages it did read: {fills}"
    );

    // The bound itself, not just its existence: the read stops on the page after the cap, so the
    // request count is exactly the cap. A one-page drift would not be visible in the assertions
    // above.
    assert_eq!(
        state.trades_history_request_count.load(Ordering::Relaxed) - control_requests,
        SPOT_REPORT_PAGE_CAP,
    );
}

/// The closed-order read is capped on the same terms as the fill read.
///
/// This drives the loop directly through a non-open report request. Startup mass status reaches it
/// as well, so the bound matters on both paths.
#[rstest]
#[tokio::test]
async fn test_spot_closed_order_pagination_stops_at_the_cap() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_unthrottled_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false, // open_only=false, so the closed-order pages are read
        None,
        None,
        None,
        None,
        None,
        None,
    );

    // Control: one page then an empty one terminates the loop, so only the closed order is read.
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));
    let control = client.generate_order_status_reports(&cmd).await.unwrap();
    let control_requests = state.closed_orders_request_count.load(Ordering::Relaxed);
    assert_eq!(control_requests, 2, "one page, then the empty page");
    assert!(
        control
            .iter()
            .any(|report| report.order_status == OrderStatus::Filled),
        "the control must actually read the closed order, or the cap run proves nothing"
    );

    // The same page on every request: the read can only return by way of the cap.
    state.closed_orders_repeat.store(true, Ordering::Relaxed);
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));

    tokio::time::timeout(
        Duration::from_secs(120),
        client.generate_order_status_reports(&cmd),
    )
    .await
    .expect("a paginated read must terminate when the venue never returns an empty page")
    .unwrap();

    assert_eq!(
        state.closed_orders_request_count.load(Ordering::Relaxed) - control_requests,
        SPOT_REPORT_PAGE_CAP,
    );
}

/// Startup mass status must read closed orders, not open orders alone.
///
/// An order that reached a terminal state while the node was down is only visible through
/// `ClosedOrders`, so an open-only mass status cannot reconcile it.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_includes_orders_only_in_closed_orders() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_unthrottled_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(mass_status.reports_complete());

    let reports = mass_status.order_reports();

    // `OCLOSED-0` exists only in the ClosedOrders payload; the OpenOrders fixture uses entirely
    // different ids, so finding it proves the closed-order read ran rather than the open one.
    let closed = reports
        .get(&VenueOrderId::from("OCLOSED-0"))
        .expect("a closed order must reach mass status");
    assert_eq!(closed.order_status, OrderStatus::Filled);

    // Open orders must still be there: reading closed orders is an addition, not a swap.
    assert!(
        reports.contains_key(&VenueOrderId::from("O26VBY-ISGAE-JP5TLU")),
        "open orders must survive the closed-order read"
    );
}

/// A closed-order read cut short by the page cap must leave the mass status incomplete.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_incomplete_when_closed_orders_hit_the_cap() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_unthrottled_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    // Control: one page then an empty one, so the read terminates normally and declares complete.
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));
    let control = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert!(
        control.reports_complete(),
        "the control must be complete, or the capped run proves nothing"
    );

    // The same page on every request: the read can only return by way of the cap.
    state.closed_orders_repeat.store(true, Ordering::Relaxed);
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));

    let capped = tokio::time::timeout(
        Duration::from_secs(120),
        client.generate_mass_status(Some(60)),
    )
    .await
    .expect("a paginated read must terminate when the venue never returns an empty page")
    .unwrap()
    .unwrap();

    assert!(
        !capped.reports_complete(),
        "a mass status whose closed-order read hit the cap must not report as complete"
    );
}

/// A bounded mass status must declare the cutoff it applied.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_declares_lookback_window() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    *state.trades_history_json.lock().await = Some(spot_trades_json(&["XBTUSDT"]));
    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        snapshot.lookback_start().is_some(),
        "a bounded mass status must record its cutoff"
    );
    assert!(snapshot.reports_complete());
}

/// A skipped historical row makes the bounded set incomplete.
#[rstest]
#[tokio::test]
async fn test_spot_mass_status_incomplete_when_historical_fill_unresolved() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    // Control: the identical payload with a resolvable pair reports complete, so the flag below
    // is driven by the unresolved instrument rather than by the payload itself.
    *state.trades_history_json.lock().await = Some(spot_trades_json(&["XBTUSDT", "ETHUSDT"]));
    let control = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert!(control.reports_complete());
    // `fill_reports` groups by venue order id, so count the fills themselves.
    let control_fills: usize = control.fill_reports().values().map(Vec::len).sum();
    assert_eq!(control_fills, 2);

    *state.trades_history_json.lock().await = Some(spot_trades_json(&["XBTUSDT", "DELISTEDPAIR"]));
    let snapshot = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(
        !snapshot.reports_complete(),
        "an unresolved historical row must mark the bounded set incomplete"
    );
    assert!(snapshot.lookback_start().is_some());
    let fills: usize = snapshot.fill_reports().values().map(Vec::len).sum();
    assert_eq!(fills, 1);
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>) {
    let account_state = AccountState::new(
        test_account_id(),
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("1.0 BTC"),
            Money::from("0 BTC"),
            Money::from("1.0 BTC"),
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

fn add_test_spot_account_to_cache(cache: &Rc<RefCell<Cache>>) {
    let account = AccountAny::Cash(CashAccount::new(test_spot_account_state(), true, false));
    cache.borrow_mut().add_account(account).unwrap();
}

fn test_spot_account_state() -> AccountState {
    AccountState::new(
        test_account_id(),
        AccountType::Cash,
        vec![
            AccountBalance::new(
                Money::from("10000 USDT"),
                Money::from("0 USDT"),
                Money::from("10000 USDT"),
            ),
            AccountBalance::new(
                Money::from("1 BTC"),
                Money::from("0 BTC"),
                Money::from("1 BTC"),
            ),
        ],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    )
}

fn add_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    add_futures_limit_order_to_cache(
        cache,
        client_order_id,
        test_instrument_id(),
        OrderSide::Buy,
        test_strategy_id(),
    )
}

fn add_futures_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
    side: OrderSide,
    strategy_id: StrategyId,
) -> OrderAny {
    add_futures_limit_order_created_at(
        cache,
        client_order_id,
        instrument_id,
        side,
        strategy_id,
        UnixNanos::default(),
    )
}

fn add_futures_limit_order_created_at(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
    side: OrderSide,
    strategy_id: StrategyId,
    ts_init: UnixNanos,
) -> OrderAny {
    let order = LimitOrder::new(
        test_trader_id(),
        strategy_id,
        instrument_id,
        client_order_id,
        side,
        Quantity::from("1"),
        Price::from("50000"),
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
        UUID4::new(),
        ts_init,
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn add_spot_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    add_spot_limit_order_on_instrument_to_cache(cache, client_order_id, test_spot_instrument_id())
}

fn add_spot_limit_order_on_instrument_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
) -> OrderAny {
    add_spot_limit_order_with_side_to_cache(cache, client_order_id, instrument_id, OrderSide::Buy)
}

fn add_spot_limit_order_with_side_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
    side: OrderSide,
) -> OrderAny {
    let order = LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        instrument_id,
        client_order_id,
        side,
        Quantity::from("0.1"),
        Price::from("50000"),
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
        UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn submit_order_command(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn modify_order_command(order: &OrderAny, venue_order_id: VenueOrderId) -> ModifyOrder {
    ModifyOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(venue_order_id),
        Some(Quantity::from("0.2")),
        Some(Price::from("49000")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn submit_order_list_command(
    order_list_id: &str,
    instrument_id: InstrumentId,
    orders: &[OrderAny],
) -> SubmitOrderList {
    let order_list = OrderList::new(
        OrderListId::from(order_list_id),
        instrument_id,
        test_strategy_id(),
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    let order_inits = orders
        .iter()
        .map(|order| order.init_event().clone())
        .collect();

    SubmitOrderList::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        order_list,
        order_inits,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn test_trader_id() -> TraderId {
    TraderId::from("TESTER-001")
}

fn test_strategy_id() -> StrategyId {
    StrategyId::from("S-001")
}

fn test_account_id() -> AccountId {
    AccountId::from("KRAKEN-001")
}

fn test_instrument_id() -> InstrumentId {
    InstrumentId::from("PI_XBTUSD.KRAKEN")
}

fn test_spot_instrument_id() -> InstrumentId {
    InstrumentId::from("BTC/USDT.KRAKEN")
}

fn cancel_order_command(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> CancelOrder {
    CancelOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(venue_order_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn spot_cancel_order_command(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> CancelOrder {
    CancelOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_spot_instrument_id(),
        client_order_id,
        Some(venue_order_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn batch_cancel_command(cancels: Vec<CancelOrder>) -> BatchCancelOrders {
    BatchCancelOrders::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn spot_batch_cancel_command(cancels: Vec<CancelOrder>) -> BatchCancelOrders {
    BatchCancelOrders::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_spot_instrument_id(),
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn cancel_all_orders_command() -> CancelAllOrders {
    CancelAllOrders::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn cancel_all_orders_command_with_side(order_side: Option<OrderSide>) -> CancelAllOrders {
    CancelAllOrders::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        order_side,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn spot_cancel_all_orders_command() -> CancelAllOrders {
    CancelAllOrders::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_spot_instrument_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn spot_cancel_all_orders_command_with_side(order_side: Option<OrderSide>) -> CancelAllOrders {
    CancelAllOrders::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        test_spot_instrument_id(),
        order_side,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

async fn wait_for_count(count: &AtomicUsize, expected: usize) {
    wait_until_async(
        || async { count.load(Ordering::Relaxed) >= expected },
        Duration::from_secs(5),
    )
    .await;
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
    .expect("Timed out waiting for execution event")
}

#[rstest]
#[tokio::test]
async fn test_spot_local_submit_failure_emits_rejected_without_request() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new("spot-submit-local-001");
    let order = add_spot_limit_order_on_instrument_to_cache(
        &cache,
        client_order_id,
        InstrumentId::from("UNKNOWN.KRAKEN"),
    );

    client.submit_order(submit_order_command(&order)).unwrap();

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
            assert!(event.reason.contains("not found"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::spot_single(true, false)]
#[case::spot_list(true, true)]
#[case::futures_single(false, false)]
#[case::futures_list(false, true)]
#[tokio::test]
async fn test_submit_denies_unsupported_order_type(#[case] spot: bool, #[case] list: bool) {
    let (client, mut rx, cache, instrument_id, state): (Box<dyn ExecutionClient>, _, _, _, _) =
        if spot {
            let (client, rx, cache, state) =
                connected_spot_client_with_command_responses(CommandResponses::default()).await;

            (
                Box::new(client),
                rx,
                cache,
                test_spot_instrument_id(),
                state,
            )
        } else {
            let (client, rx, cache, state) =
                connected_client_with_command_responses(CommandResponses::default()).await;
            (Box::new(client), rx, cache, test_instrument_id(), state)
        };

    while rx.try_recv().is_ok() {}

    let order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("unsupported-order-type"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.1"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if list {
        client
            .submit_order_list(submit_order_list_command(
                "OL-UNSUPPORTED-TYPE",
                instrument_id,
                std::slice::from_ref(&order),
            ))
            .unwrap();
    } else {
        client.submit_order(submit_order_command(&order)).unwrap();
    }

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
    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 0);
    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::spot(true)]
#[case::futures(false)]
#[tokio::test]
async fn test_list_dispatches_supported_order_after_denying_unsupported_sibling(
    #[case] spot: bool,
) {
    let limit_id = ClientOrderId::from("valid-sibling");

    let (client, mut rx, cache, limit, state): (Box<dyn ExecutionClient>, _, _, _, _) = if spot {
        let (addr, state) = start_test_server().await.unwrap();
        let (mut client, rx, cache) =
            create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = true);
        add_test_spot_account_to_cache(&cache);
        client.connect().await.unwrap();
        let limit = add_spot_limit_order_to_cache(&cache, limit_id);
        (Box::new(client), rx, cache, limit, state)
    } else {
        let (client, rx, cache, state) =
            connected_client_with_command_responses(CommandResponses::default()).await;
        let limit = add_limit_order_to_cache(&cache, limit_id);
        (Box::new(client), rx, cache, limit, state)
    };

    let instrument_id = limit.instrument_id();
    let unsupported = OrderTestBuilder::new(OrderType::MarketToLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("unsupported-sibling"))
        .quantity(Quantity::from("0.1"))
        .build();
    cache
        .borrow_mut()
        .add_order(unsupported.clone(), None, None, false)
        .unwrap();
    let unsupported_id = unsupported.client_order_id();

    client
        .submit_order_list(submit_order_list_command(
            "OL-UNSUPPORTED-SIBLING",
            instrument_id,
            &[unsupported, limit],
        ))
        .unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("Expected OrderDenied, was {event:?}");
    };

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

    let ExecutionEvent::Order(OrderEventAny::Submitted(submitted)) = event else {
        panic!("Expected OrderSubmitted, was {event:?}");
    };

    let expected_requests = if spot {
        &state.submit_request_count
    } else {
        &state.batch_submit_request_count
    };

    wait_for_count(expected_requests, 1).await;

    assert_eq!(denied.client_order_id, unsupported_id);
    assert_eq!(denied.reason, "UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT");
    assert_eq!(submitted.client_order_id, limit_id);
    assert_eq!(
        state.submit_request_count.load(Ordering::Relaxed),
        usize::from(spot)
    );
    assert_eq!(
        state.batch_submit_request_count.load(Ordering::Relaxed),
        usize::from(!spot)
    );
    assert_eq!(
        state.ws_batch_submit_request_count.load(Ordering::Relaxed),
        0
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_ambiguous_submit_failure_does_not_emit_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("spot-submit-ambiguous-001");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if event.client_order_id == client_order_id)
    })
    .await;

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_spot_structured_submit_rejection_emits_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::StructuredReject,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("spot-submit-rejected-001");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();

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
            assert!(event.reason.contains("EOrder:Insufficient funds"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

fn spot_sparse_order_frame(index: usize, venue_order_id: &str) -> String {
    captured_restored_order_frame(index, |exec| {
        assert!(exec.get("symbol").is_none() && exec.get("cl_ord_id").is_none());
        exec["order_id"] = json!(venue_order_id);
    })
}

/// An executions message carrying `frame`, then a frame of an external order, whose report shows the
/// client dispatched `frame`.
fn with_external_order_frame(frame: &str) -> String {
    let mut message: Value = serde_json::from_str(frame).unwrap();

    let external: Value = serde_json::from_str(&captured_restored_order_frame(0, |exec| {
        exec["order_id"] = json!("O-EXTERNAL");
        exec["symbol"] = json!("BTC/USDT");
    }))
    .unwrap();

    let entries = message["data"].as_array_mut().unwrap();
    entries.push(external["data"][0].clone());
    message.to_string()
}

async fn recv_external_order_report(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>) {
    recv_until(rx, |event| {
        matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _))
                if report.venue_order_id == VenueOrderId::from("O-EXTERNAL")
        )
    })
    .await;
}

/// Asserts the next order events accept and cancel `client_order_id` under `venue_order_id`.
async fn assert_accepted_then_canceled(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    client_order_id: ClientOrderId,
    venue_order_id: &str,
) {
    for expected in [OrderEventType::Accepted, OrderEventType::Canceled] {
        let event = recv_until(rx, |event| {
            matches!(event, ExecutionEvent::Order(event) if event.client_order_id() == client_order_id)
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            unreachable!();
        };

        assert_eq!(event.event_type(), expected);
        assert_eq!(
            event.venue_order_id(),
            Some(VenueOrderId::from(venue_order_id))
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_spot_rest_submit_takes_a_sparse_cancel_frame_that_precedes_its_reply() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::from("spot-rest-early-cancel");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);
    let (release, released) = tokio::sync::oneshot::channel();
    hold_response_for_message(
        &state,
        "/0/private/AddOrder",
        with_external_order_frame(&spot_sparse_order_frame(4, "S-SUBMIT")),
        released,
    )
    .await;

    client.submit_order(submit_order_command(&order)).unwrap();
    recv_external_order_report(&mut rx).await;
    release.send(()).expect("submit response was not held");

    assert_accepted_then_canceled(&mut rx, client_order_id, "S-SUBMIT").await;
}

#[rstest]
#[tokio::test]
async fn test_spot_rest_batch_takes_a_sparse_cancel_frame_that_precedes_its_reply() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::Mixed,
            ..Default::default()
        })
        .await;

    let placed_id = ClientOrderId::from("spot-list-early-001");
    let rejected_id = ClientOrderId::from("spot-list-early-002");

    let orders = [
        add_spot_limit_order_to_cache(&cache, placed_id),
        add_spot_limit_order_to_cache(&cache, rejected_id),
    ];

    let (release, released) = tokio::sync::oneshot::channel();
    hold_response_for_message(
        &state,
        "/0/private/AddOrderBatch",
        with_external_order_frame(&spot_sparse_order_frame(4, "S-BATCH-0")),
        released,
    )
    .await;

    client
        .submit_order_list(submit_order_list_command(
            "SPOT-LIST-EARLY",
            test_spot_instrument_id(),
            &orders,
        ))
        .unwrap();
    recv_external_order_report(&mut rx).await;
    release.send(()).expect("batch response was not held");

    assert_accepted_then_canceled(&mut rx, placed_id, "S-BATCH-0").await;
}

#[rstest]
#[tokio::test]
async fn test_spot_rest_submit_links_a_sparse_cancel_frame() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::from("spot-rest-sparse-cancel");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);
    let instrument_id = order.instrument_id();
    let venue_order_id = VenueOrderId::from("S-SUBMIT");
    let frame = spot_sparse_order_frame(4, venue_order_id.as_str());

    client.submit_order(submit_order_command(&order)).unwrap();

    // Replay the sparse frame until the REST reply has linked it to the submitted order
    let mut placement = None;
    wait_until_async(
        || {
            placement = std::iter::from_fn(|| rx.try_recv().ok()).find(|event| {
                matches!(
                    event,
                    ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Rejected(_))
                )
            });

            if placement.is_none() {
                state.ws_message_tx.send(frame.clone()).unwrap();
            }

            std::future::ready(placement.is_some())
        },
        Duration::from_secs(5),
    )
    .await;

    let Some(ExecutionEvent::Order(OrderEventAny::Accepted(accepted))) = placement else {
        panic!("Unexpected placement event: {placement:?}");
    };

    let canceled = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_)))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = canceled else {
        panic!("Unexpected cancel event: {canceled:?}");
    };

    assert_eq!(
        accepted.ts_event,
        UnixNanos::from(1_767_225_603_000_000_000)
    );
    assert_eq!(
        (
            accepted.client_order_id,
            accepted.venue_order_id,
            accepted.instrument_id
        ),
        (client_order_id, venue_order_id, instrument_id),
    );
    assert_eq!(
        (
            canceled.client_order_id,
            canceled.venue_order_id,
            canceled.instrument_id
        ),
        (client_order_id, Some(venue_order_id), instrument_id),
    );
}

#[rstest]
#[case::first_connect(0)]
#[case::after_reconnect(1)]
#[tokio::test]
async fn test_spot_ws_order_response_reaches_engine(#[case] reconnects: usize) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = true);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    for _ in 0..reconnects {
        client.disconnect().await.unwrap();
        client.connect().await.unwrap();
    }

    let client_order_id = ClientOrderId::new("spot-ws-submit-001");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);
    client.submit_order(submit_order_command(&order)).unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_)))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        panic!("Expected OrderAccepted event, was {event:?}");
    };

    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(
        accepted.venue_order_id,
        VenueOrderId::from(SPOT_WS_VENUE_ORDER_ID)
    );

    state
        .ws_message_tx
        .send(spot_sparse_order_frame(4, SPOT_WS_VENUE_ORDER_ID))
        .unwrap();

    let cancel = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_)))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Canceled(cancel)) = cancel else {
        panic!("Expected OrderCanceled event, was {cancel:?}");
    };

    assert_eq!(
        (cancel.client_order_id, cancel.venue_order_id),
        (client_order_id, Some(accepted.venue_order_id))
    );
}

/// A same-instrument order list goes out as one WebSocket `batch_add`, and Kraken's documented
/// response accepts each order with its venue order ID.
#[rstest]
#[tokio::test]
async fn test_spot_ws_batch_add_response_reaches_engine() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = true);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    let ids = [
        ClientOrderId::new("spot-ws-batch-001"),
        ClientOrderId::new("spot-ws-batch-002"),
    ];

    let orders: Vec<OrderAny> = ids
        .iter()
        .map(|id| add_spot_limit_order_to_cache(&cache, *id))
        .collect();

    client
        .submit_order_list(submit_order_list_command(
            "SPOT-WS-BATCH",
            test_spot_instrument_id(),
            &orders,
        ))
        .unwrap();

    for (index, client_order_id) in ids.iter().enumerate() {
        let event = recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::Accepted(accepted))
                    if accepted.client_order_id == *client_order_id
            )
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
            panic!("Expected OrderAccepted event, was {event:?}");
        };

        assert_eq!(
            accepted.venue_order_id,
            VenueOrderId::from(spot_ws_batch_venue_order_id(index).as_str())
        );
    }

    for (index, client_order_id) in ids.into_iter().enumerate() {
        let venue_id = spot_ws_batch_venue_order_id(index);
        state
            .ws_message_tx
            .send(spot_sparse_order_frame(4, &venue_id))
            .unwrap();

        let cancel = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_)))
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::Canceled(cancel)) = cancel else {
            panic!("Expected OrderCanceled event, was {cancel:?}");
        };

        assert_eq!(
            (cancel.client_order_id, cancel.venue_order_id),
            (client_order_id, Some(VenueOrderId::new(venue_id)))
        );
    }

    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 0);
}

/// Kraken takes a GTD expiry to the second and rejects a `+00:00` offset, so each order sent over
/// the WebSocket, alone or in a batch, states its own expiry in whole seconds with a `Z` suffix.
#[rstest]
#[case::add_order(1)]
#[case::batch_add(2)]
#[tokio::test]
async fn test_spot_ws_submit_sends_gtd_expiry_in_whole_seconds(#[case] order_count: usize) {
    let expiries = [
        (1_767_323_045_123_456_789, "2026-01-02T03:04:05Z"),
        (1_767_413_106_987_654_321, "2026-01-03T04:05:06Z"),
    ];

    let expiries = &expiries[..order_count];
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = true);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    let orders: Vec<OrderAny> = expiries
        .iter()
        .enumerate()
        .map(|(index, (expire_time, _))| {
            OrderTestBuilder::new(OrderType::Limit)
                .trader_id(test_trader_id())
                .strategy_id(test_strategy_id())
                .instrument_id(test_spot_instrument_id())
                .client_order_id(ClientOrderId::new(format!("spot-ws-gtd-{index:03}")))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.1"))
                .price(Price::from("50000"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(*expire_time))
                .build()
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*KRAKEN_CLIENT_ID), false)
            .unwrap();
    }

    if let [order] = orders.as_slice() {
        client.submit_order(submit_order_command(order)).unwrap();
    } else {
        client
            .submit_order_list(submit_order_list_command(
                "SPOT-WS-GTD",
                test_spot_instrument_id(),
                &orders,
            ))
            .unwrap();
    }

    wait_until_async(
        || async { state.ws_submit_requests.lock().unwrap().len() >= order_count },
        Duration::from_secs(5),
    )
    .await;
    let sent: Vec<_> = state
        .ws_submit_requests
        .lock()
        .unwrap()
        .iter()
        .map(|order| (order["time_in_force"].clone(), order["expire_time"].clone()))
        .collect();
    let expected: Vec<_> = expiries
        .iter()
        .map(|(_, sent)| (json!("GTD"), json!(sent)))
        .collect();
    assert_eq!(sent, expected);
    assert_eq!(
        state.ws_batch_submit_request_count.load(Ordering::Relaxed),
        usize::from(order_count > 1)
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_post_submit_lookup_failure_is_resolved_by_later_stream_acceptance() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::Success,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-submit-ambiguous-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if event.client_order_id == client_order_id)
    })
    .await;

    state
        .ws_message_tx
        .send(
            json!({
                "feed": "open_orders",
                "order": {
                    "instrument": "PI_XBTUSD",
                    "time": 1_567_702_877_410_i64,
                    "last_update_time": 1_567_702_877_410_i64,
                    "qty": 1,
                    "filled": 0,
                    "limit_price": 50_000,
                    "stop_price": 0,
                    "type": "limit",
                    "order_id": "F-LATER-ACCEPT",
                    "cli_ord_id": client_order_id.as_str(),
                    "direction": 0,
                    "reduce_only": false
                },
                "is_cancel": false,
                "reason": "new_placed_order_by_user"
            })
            .to_string(),
        )
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Accepted(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, VenueOrderId::from("F-LATER-ACCEPT"));
        }
        other => panic!("Expected OrderAccepted event, was {other:?}"),
    }
}

/// An order that only Kraken's `open_orders_snapshot` listed reports its cancel frame, which names
/// just the order ID, at the snapshot's instrument and quantity. The snapshot itself reports nothing.
#[rstest]
#[tokio::test]
async fn test_futures_order_resting_at_startup_reports_its_cancel_only_frame() {
    let (_client, mut rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let cancel = json!({
        "feed": "open_orders",
        "order_id": "723ba95f-13b7-418b-8fcf-ab7ba6620555",
        "is_cancel": true,
        "reason": "cancelled_by_user",
    });

    state
        .ws_message_tx
        .send(load_test_data("ws_futures_open_orders_snapshot.json"))
        .unwrap();
    state.ws_message_tx.send(cancel.to_string()).unwrap();

    match recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await
    {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(
                (
                    report.venue_order_id,
                    report.order_status,
                    report.instrument_id,
                    report.quantity,
                ),
                (
                    VenueOrderId::from("723ba95f-13b7-418b-8fcf-ab7ba6620555"),
                    OrderStatus::Canceled,
                    InstrumentId::from("PI_XBTUSD.KRAKEN"),
                    Quantity::from("1000"),
                ),
            );
        }
        other => panic!("Expected an order status report, was {other:?}"),
    }
}

/// An update of a trailing stop placed outside the client, taken from Kraken's documented
/// `open_orders_snapshot`, reaches the engine as an accepted stop-market order at its current
/// trigger, and Kraken's documented cancel frame, which names only the order ID, closes it.
#[rstest]
#[tokio::test]
async fn test_futures_external_trailing_stop_reports_as_a_stop_market_order_until_canceled() {
    let (_client, mut rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let mut snapshot: Value = serde_json::from_str(&load_test_data(
        "ws_futures_open_orders_snapshot_trailing_stop.json",
    ))
    .unwrap();
    let mut order = snapshot["orders"][1].take();
    assert_eq!(order["type"], "trailing_stop");
    order["instrument"] = json!("PI_XBTUSD");
    let update = json!({
        "feed": "open_orders",
        "order": order,
        "is_cancel": false,
        "reason": "new_placed_order_by_user",
    });

    state.ws_message_tx.send(update.to_string()).unwrap();

    match recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await
    {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(
                report.venue_order_id,
                VenueOrderId::from("59302619-41d2-4f0b-941f-7e7914760ad3"),
            );
            assert_eq!(
                (
                    report.order_status,
                    report.order_type,
                    report.trigger_price,
                    report.trigger_type,
                    report.time_in_force,
                    report.post_only,
                ),
                (
                    OrderStatus::Accepted,
                    OrderType::StopMarket,
                    Some(Price::from("3200.1")),
                    Some(TriggerType::MarkPrice),
                    TimeInForce::Gtc,
                    false,
                ),
            );
        }
        other => panic!("Expected an order status report, was {other:?}"),
    }

    let cancel = json!({
        "feed": "open_orders",
        "order_id": "59302619-41d2-4f0b-941f-7e7914760ad3",
        "is_cancel": true,
        "reason": "cancelled_by_user",
    });
    state.ws_message_tx.send(cancel.to_string()).unwrap();

    match recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await
    {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(
                (report.venue_order_id, report.order_status),
                (
                    VenueOrderId::from("59302619-41d2-4f0b-941f-7e7914760ad3"),
                    OrderStatus::Canceled,
                ),
            );
        }
        other => panic!("Expected an order status report, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_futures_structured_submit_rejection_emits_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::StructuredReject,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-submit-rejected-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();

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
            assert!(event.reason.contains("insufficientAvailableFunds"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_futures_unknown_submit_status_does_not_emit_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::UnknownStatus,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-submit-unknown-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if event.client_order_id == client_order_id)
    })
    .await;

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_futures_ioc_would_not_execute_submit_emits_rejected() {
    // iocWouldNotExecute is a definitive rejection, unlike an unknown status
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::IocWouldNotExecute,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-submit-ioc-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();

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
            assert!(event.reason.contains("iocWouldNotExecute"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

/// A send response refusing the order emits `OrderRejected`, whether a send status or an error code
/// states the refusal, and flags the rejection as due to post-only only for that status.
#[rstest]
#[case::status(
    r#"{"result":"success","sendStatus":{"status":"invalidPrice","orderEvents":[]}}"#,
    "invalidPrice",
    false
)]
#[case::error_code(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"cancelOnly"}"#,
    "cancelOnly",
    false
)]
#[case::post_only_under_an_error_result(
    r#"{"result":"error","sendStatus":{"status":"postWouldExecute","orderEvents":[]}}"#,
    "POST_ONLY_REJECTED",
    true
)]
#[tokio::test]
async fn test_futures_refused_submit_emits_rejected(
    #[case] body: &'static str,
    #[case] expected_reason: &str,
    #[case] expected_due_post_only: bool,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::Body(body),
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-submit-refused-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();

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
            assert!(event.reason.contains(expected_reason), "{}", event.reason);
            assert_eq!(event.due_post_only, expected_due_post_only);
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

/// A send response that does not establish whether the venue placed the order emits no
/// `OrderRejected`, so the private feed can still accept the order.
#[rstest]
#[case::rate_limited(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"apiLimitExceeded"}"#
)]
#[case::server_error(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"Server Error"}"#
)]
#[case::placed_under_an_error_result(
    r#"{"result":"error","sendStatus":{"status":"placed","order_id":"F-SUBMIT"}}"#
)]
#[tokio::test]
async fn test_futures_unsettled_submit_is_resolved_by_later_stream_acceptance(
    #[case] body: &'static str,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            submit: OrderCommandResponse::Body(body),
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-submit-unsettled-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if event.client_order_id == client_order_id)
    })
    .await;

    state
        .ws_message_tx
        .send(
            json!({
                "feed": "open_orders",
                "order": {
                    "instrument": "PI_XBTUSD",
                    "time": 1_567_702_877_410_i64,
                    "last_update_time": 1_567_702_877_410_i64,
                    "qty": 1,
                    "filled": 0,
                    "limit_price": 50_000,
                    "stop_price": 0,
                    "type": "limit",
                    "order_id": "F-LATER-ACCEPT",
                    "cli_ord_id": client_order_id.as_str(),
                    "direction": 0,
                    "reduce_only": false
                },
                "is_cancel": false,
                "reason": "new_placed_order_by_user"
            })
            .to_string(),
        )
        .unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_order_id
        )
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        panic!("Expected OrderAccepted event, was {event:?}");
    };

    assert_eq!(
        accepted.venue_order_id,
        VenueOrderId::from("F-LATER-ACCEPT")
    );
}

/// Applies an `OrderSubmitted`, mirroring an order the venue may already hold while the cache
/// still records it as submitted.
fn mark_cached_order_submitted(cache: &Rc<RefCell<Cache>>, order: &OrderAny) {
    let submitted = OrderSubmitted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        test_account_id(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();
}

/// Applies an `OrderSubmitted`, then an `OrderRejected`, closing the order without a venue order ID
/// as a venue rejection of the submission does.
fn mark_cached_order_rejected(cache: &Rc<RefCell<Cache>>, order: &OrderAny) {
    mark_cached_order_submitted(cache, order);

    let rejected = OrderRejected::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        test_account_id(),
        "post only would execute".into(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        false,
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Rejected(rejected))
        .unwrap();
}

/// Leaves a cached order open with no venue order ID, as a cancel sent while the venue holds a
/// submission does, so the orders-status window can only be asked by client order ID.
fn mark_cached_order_pending_cancel_while_held(cache: &Rc<RefCell<Cache>>, order: &OrderAny) {
    mark_cached_order_submitted(cache, order);

    let pending_cancel = OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(test_account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();
}

/// An `/orders/status` body with one entry per `(orderId, cliOrdId, symbol, side, status, filled)`.
fn orders_status_body(entries: &[(&str, &str, &str, &str, &str, u32)]) -> String {
    orders_status_body_updated_at(entries, "2026-09-12T04:05:06.300Z")
}

/// As `orders_status_body`, with every entry last updated at `last_update`.
fn orders_status_body_updated_at(
    entries: &[(&str, &str, &str, &str, &str, u32)],
    last_update: &str,
) -> String {
    let orders: Vec<Value> = entries
        .iter()
        .map(|(order_id, cli_ord_id, symbol, side, status, filled)| {
            json!({
                "order": {
                    "type": "ORDER",
                    "orderId": order_id,
                    "cliOrdId": cli_ord_id,
                    "symbol": symbol,
                    "side": side,
                    "quantity": 5,
                    "filled": filled,
                    "limitPrice": 50000.0,
                    "reduceOnly": false,
                    "timestamp": "2026-09-12T04:05:06.100Z",
                    "lastUpdateTimestamp": last_update,
                    "algoId": null,
                    "priceTriggerOptions": null,
                    "triggerTime": null
                },
                "status": status,
                "updateReason": null,
                "error": null
            })
        })
        .collect();

    json!({ "result": "success", "orders": orders }).to_string()
}

/// Applies an `OrderAccepted` carrying the venue order ID, mirroring how the
/// engine records a venue ID on a cached order once the venue acknowledges it.
fn set_venue_order_id_on_cached_order(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    venue_order_id: &str,
) {
    accept_cached_order_at(cache, order, venue_order_id, UnixNanos::default());
}

/// As [`set_venue_order_id_on_cached_order`], with the acceptance stamped at `ts_event`.
fn accept_cached_order_at(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    venue_order_id: &str,
    ts_event: UnixNanos,
) {
    let accepted = OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from(venue_order_id),
        test_account_id(),
        UUID4::new(),
        ts_event,
        ts_event,
        false,
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();
}

const ORDERS_STATUS_PART_FILLED_CANCEL: &str = r#"{
    "result": "success",
    "orders": [
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-001",
                "cliOrdId": "futures-held-001",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 5,
                "filled": 2,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.300Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "CANCELLED",
            "updateReason": "PARTIAL_FILL",
            "error": null
        }
    ]
}"#;

const ORDERS_STATUS_ENTERED_BOOK: &str = r#"{
    "result": "success",
    "orders": [
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-002",
                "cliOrdId": "futures-held-002",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 1,
                "filled": 0,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.100Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "ENTERED_BOOK",
            "updateReason": null,
            "error": null
        },
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-004",
                "cliOrdId": "futures-held-004",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 2,
                "filled": 1,
                "limitPrice": 50100.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.200Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "ENTERED_BOOK",
            "updateReason": "PARTIAL_FILL",
            "error": null
        }
    ]
}"#;

const ORDERS_STATUS_HELD_BY_CLIENT_ID: &str = r#"{
    "result": "success",
    "orders": [
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-003",
                "cliOrdId": "cli+ord&id=001",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 1,
                "filled": 0,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.100Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "ENTERED_BOOK",
            "updateReason": null,
            "error": null
        }
    ]
}"#;

#[rstest]
#[case::spot(true)]
#[case::futures(false)]
#[tokio::test]
async fn test_mass_status_captures_collection_start(#[case] spot: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let before = get_atomic_clock_realtime().get_time_ns();

    let snapshot = if spot {
        // Connect first so instruments are cached, as they are on the production path: an
        // unresolvable pair now fails the read rather than being dropped from it.
        let (mut client, _rx, cache) = create_test_spot_execution_client(addr);
        add_test_spot_account_to_cache(&cache);
        client.connect().await.unwrap();
        client.generate_mass_status(None).await.unwrap().unwrap()
    } else {
        let (client, _rx, _cache) = create_test_execution_client(addr);
        client.generate_mass_status(None).await.unwrap().unwrap()
    };

    let request_ts = state.collection_request_ts.lock().await.unwrap();

    assert!(snapshot.ts_init >= before);
    assert!(snapshot.ts_init <= request_ts);
}

/// A held order's status row with an invalid venue order ID fails the lookup rather than reading
/// the order as absent, and that fails the read that needs the window.
#[rstest]
#[tokio::test]
async fn test_futures_mass_status_fails_on_an_orders_status_row_with_an_invalid_order_id() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-001"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-001");
    *state.orders_status_response.lock().await =
        Some(ORDERS_STATUS_PART_FILLED_CANCEL.replace("V-HELD-001", ""));

    let error = client.generate_mass_status(None).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(
        message.contains("Invalid order_id '' in Kraken futures order status"),
        "{message}"
    );
    assert!(
        message.contains("treating the lookup as failed"),
        "{message}"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_mass_status_converges_part_filled_hold_from_orders_status() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-001"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-001");
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_PART_FILLED_CANCEL.to_string());

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    let order_reports = mass_status.order_reports();
    let report = order_reports
        .get(&VenueOrderId::from("V-HELD-001"))
        .expect("held order resolved from the orders-status window");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.filled_qty, Quantity::from("2"));
    assert_eq!(report.cancel_reason.as_deref(), Some("PARTIAL_FILL"));
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("futures-held-001"))
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_open_order_reports_include_orders_status_window() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-002"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-002");
    let part_filled_order =
        add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-004"));
    set_venue_order_id_on_cached_order(&cache, &part_filled_order, "V-HELD-004");
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_ENTERED_BOOK.to_string());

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

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    let report = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("V-HELD-002"))
        .expect("held order reported from the orders-status window");

    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.filled_qty, Quantity::from("0"));

    // Same window also reports a part-filled open order, not a fresh accept
    let part_filled = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("V-HELD-004"))
        .expect("part-filled order reported from the orders-status window");

    assert_eq!(part_filled.order_status, OrderStatus::PartiallyFilled);
    assert_eq!(part_filled.filled_qty, Quantity::from("1"));
}

/// A client order ID longer than 18 characters.
const LONG_CLIENT_ORDER_ID: &str = "O-20260912-040506-001-001-1";
/// Another order's ID that shortens to the same 18 characters.
const LONG_CLIENT_ORDER_ID_OTHER_DAY: &str = "O-20260911-040506-001-001-1";
/// `O` plus the last 17 characters of either ID above, the form the venue holds an order sent with
/// a shortened ID under.
const SHORTENED_CLIENT_ORDER_ID: &str = "O-040506-001-001-1";

/// A window report carries the full client order ID of the cached order it describes, whether the
/// adapter asks about that order by venue order ID or, holding none, by both forms of its client
/// order ID: reconciliation matches a report carrying a client order ID by that ID alone. A
/// canceled order with executions passes unpriced.
#[rstest]
#[case::bulk_by_venue_order_id(false, true)]
#[case::bulk_by_client_order_id(false, false)]
#[case::mass_status_by_venue_order_id(true, true)]
#[case::mass_status_by_client_order_id(true, false)]
#[tokio::test]
async fn test_futures_orders_status_window_report_carries_the_full_client_order_id(
    #[case] mass_status: bool,
    #[case] has_venue_order_id: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID));
    if has_venue_order_id {
        set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-010");
    } else {
        mark_cached_order_pending_cancel_while_held(&cache, &order);
    }

    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
        "V-HELD-010",
        SHORTENED_CLIENT_ORDER_ID,
        "PI_XBTUSD",
        "buy",
        "CANCELLED",
        2,
    )]));

    let reports: Vec<OrderStatusReport> = if mass_status {
        let mass_status = client
            .generate_mass_status(None)
            .await
            .unwrap()
            .expect("mass status available");
        mass_status.order_reports().values().cloned().collect()
    } else {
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

        client.generate_order_status_reports(&cmd).await.unwrap()
    };

    let report = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("V-HELD-010"))
        .expect("held order reported from the orders-status window");

    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from(LONG_CLIENT_ORDER_ID))
    );
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.filled_qty, Quantity::from("2"));
    assert_eq!(report.avg_px, None);

    let body = state
        .orders_status_request_body
        .lock()
        .await
        .clone()
        .expect("orders-status request recorded");

    // A held order is asked about under both forms the venue can hold it under
    let expected_body = if has_venue_order_id {
        "orderIds=V-HELD-010".to_string()
    } else {
        format!("cliOrdIds={LONG_CLIENT_ORDER_ID}&cliOrdIds={SHORTENED_CLIENT_ORDER_ID}")
    };

    assert_eq!(body, expected_body);
}

/// A client order ID, in full or shortened, names an order queried by client order ID only when
/// exactly one queried order and exactly one report without an indexed venue order ID hold it, and
/// the report's instrument and side are the order's. Two reports that would name one order, one
/// echoing each form, name neither. Any other report is withheld, since it cannot be tied to
/// exactly one cached order. A report whose venue order ID the cache indexes keeps that order's ID.
#[rstest]
#[case::one_queried_order_and_one_report(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[("V-HELD-011", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy")],
    &[("V-HELD-011", Some(LONG_CLIENT_ORDER_ID), 1)],
)]
#[case::two_queried_orders_share_it(
    &[LONG_CLIENT_ORDER_ID, LONG_CLIENT_ORDER_ID_OTHER_DAY],
    &[],
    &[("V-HELD-011", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy")],
    &[("V-HELD-011", None, 0)],
)]
#[case::two_reports_share_it(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[
        ("V-HELD-011", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
        ("V-HELD-012", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
    ],
    &[("V-HELD-011", None, 0), ("V-HELD-012", None, 0)],
)]
#[case::indexed_report_keeps_its_order(
    &[LONG_CLIENT_ORDER_ID],
    &[(LONG_CLIENT_ORDER_ID_OTHER_DAY, "V-HELD-012")],
    &[
        ("V-HELD-011", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
        ("V-HELD-012", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
    ],
    // Both requests return both entries, which the response holds once each
    &[("V-HELD-011", Some(LONG_CLIENT_ORDER_ID), 1), ("V-HELD-012", Some(LONG_CLIENT_ORDER_ID_OTHER_DAY), 1)],
)]
#[case::unshortened_client_order_id(
    &["futures-held-014"],
    &[],
    &[("V-HELD-014", "futures-held-014", "PI_XBTUSD", "buy")],
    &[("V-HELD-014", Some("futures-held-014"), 1)],
)]
#[case::another_instrument(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[("V-HELD-011", SHORTENED_CLIENT_ORDER_ID, "PF_ETHUSD", "buy")],
    &[("V-HELD-011", None, 0)],
)]
#[case::other_side(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[("V-HELD-011", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "sell")],
    &[("V-HELD-011", None, 0)],
)]
#[case::unqueried_report(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[("V-HELD-013", "futures-held-013", "PI_XBTUSD", "buy")],
    &[("V-HELD-013", None, 0)],
)]
#[case::full_id_one_queried_order_and_one_report(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[("V-HELD-016", LONG_CLIENT_ORDER_ID, "PI_XBTUSD", "buy")],
    &[("V-HELD-016", Some(LONG_CLIENT_ORDER_ID), 1)],
)]
#[case::full_id_two_reports_share_it(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[
        ("V-HELD-016", LONG_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
        ("V-HELD-017", LONG_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
    ],
    &[("V-HELD-016", None, 0), ("V-HELD-017", None, 0)],
)]
#[case::full_and_shortened_reports_name_one_order(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[
        ("V-HELD-016", LONG_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
        ("V-HELD-018", SHORTENED_CLIENT_ORDER_ID, "PI_XBTUSD", "buy"),
    ],
    &[("V-HELD-016", None, 0), ("V-HELD-018", None, 0)],
)]
#[case::full_id_another_instrument(
    &[LONG_CLIENT_ORDER_ID],
    &[],
    &[("V-HELD-016", LONG_CLIENT_ORDER_ID, "PF_ETHUSD", "buy")],
    &[("V-HELD-016", None, 0)],
)]
#[tokio::test]
async fn test_futures_orders_status_window_report_names_only_an_unambiguous_order(
    #[case] held: &[&str],
    #[case] accepted: &[(&str, &str)],
    #[case] window: &[(&str, &str, &str, &str)],
    #[case] expected: &[(&str, Option<&str>, usize)],
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    for client_order_id in held {
        let order = add_limit_order_to_cache(&cache, ClientOrderId::new(client_order_id));
        mark_cached_order_pending_cancel_while_held(&cache, &order);
    }

    for (client_order_id, venue_order_id) in accepted {
        let order = add_limit_order_to_cache(&cache, ClientOrderId::new(client_order_id));
        set_venue_order_id_on_cached_order(&cache, &order, venue_order_id);
    }

    let entries: Vec<(&str, &str, &str, &str, &str, u32)> = window
        .iter()
        .map(|(venue_order_id, cli_ord_id, symbol, side)| {
            (
                *venue_order_id,
                *cli_ord_id,
                *symbol,
                *side,
                "ENTERED_BOOK",
                0,
            )
        })
        .collect();

    *state.orders_status_response.lock().await = Some(orders_status_body(&entries));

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

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();
    for (venue_order_id, client_order_id, count) in expected {
        let named: Vec<Option<ClientOrderId>> = reports
            .iter()
            .filter(|report| report.venue_order_id == VenueOrderId::from(*venue_order_id))
            .map(|report| report.client_order_id)
            .collect();
        let expected_named = vec![client_order_id.map(ClientOrderId::from); *count];
        assert_eq!(named, expected_named, "{venue_order_id}");
    }
}

/// The window entry's placement time, 2026-09-12T04:05:06.100Z.
const WINDOW_ENTRY_PLACED_NS: u64 = 1_789_185_906_100_000_000;

/// A client order ID, full or shortened, names only a venue order placed no more than five
/// seconds, the allowance for skew between the node's and the venue's clocks, before the cached
/// order's creation, so an older order whose client order ID shortens alike, or that reused it, is
/// withheld.
#[rstest]
#[case::created_before_placement(WINDOW_ENTRY_PLACED_NS - 1_000_000_000, true)]
#[case::created_at_placement(WINDOW_ENTRY_PLACED_NS, true)]
#[case::created_within_clock_skew(WINDOW_ENTRY_PLACED_NS + 200_000_000, true)]
#[case::created_at_clock_skew_bound(WINDOW_ENTRY_PLACED_NS + 5_000_000_000, true)]
#[case::created_past_clock_skew(WINDOW_ENTRY_PLACED_NS + 5_000_000_001, false)]
#[case::created_a_day_after_placement(WINDOW_ENTRY_PLACED_NS + 86_400_000_000_000, false)]
#[tokio::test]
async fn test_futures_orders_status_window_report_names_an_order_placed_after_its_creation(
    #[case] created_ns: u64,
    #[case] named: bool,
    #[values(LONG_CLIENT_ORDER_ID, SHORTENED_CLIENT_ORDER_ID)] echoed: &str,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_futures_limit_order_created_at(
        &cache,
        ClientOrderId::new(LONG_CLIENT_ORDER_ID),
        test_instrument_id(),
        OrderSide::Buy,
        test_strategy_id(),
        UnixNanos::from(created_ns),
    );
    mark_cached_order_pending_cancel_while_held(&cache, &order);
    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
        "V-HELD-015",
        echoed,
        "PI_XBTUSD",
        "buy",
        "ENTERED_BOOK",
        0,
    )]));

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

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    let expected: Vec<Option<ClientOrderId>> = if named {
        vec![Some(ClientOrderId::from(LONG_CLIENT_ORDER_ID))]
    } else {
        Vec::new()
    };

    let reported: Vec<Option<ClientOrderId>> = reports
        .iter()
        .filter(|report| report.venue_order_id == VenueOrderId::from("V-HELD-015"))
        .map(|report| report.client_order_id)
        .collect();
    assert_eq!(reported, expected);
}

/// When the venue-ID and client-order-ID requests both return one order, one report survives, the
/// order's latest window state whichever request ran later: a closed state over an open one, else
/// the later venue update, else the larger filled quantity. The rules that follow apply to it, so a
/// fully executed one is withheld and leaves mass status incomplete.
#[rstest]
#[case::later_request_cancels(
    ("ENTERED_BOOK", 0, 300),
    ("CANCELLED", 0, 400),
    Some((OrderStatus::Canceled, "0", 400)),
)]
#[case::closed_state_outranks_a_later_open_update(
    ("CANCELLED", 0, 300),
    ("ENTERED_BOOK", 0, 400),
    Some((OrderStatus::Canceled, "0", 300)),
)]
#[case::later_update_carries_a_fill(
    ("ENTERED_BOOK", 0, 300),
    ("ENTERED_BOOK", 2, 400),
    Some((OrderStatus::PartiallyFilled, "2", 400)),
)]
#[case::later_update_without_a_fill(
    ("ENTERED_BOOK", 0, 300),
    ("ENTERED_BOOK", 0, 400),
    Some((OrderStatus::Accepted, "0", 400)),
)]
#[case::earlier_request_updated_later(
    ("ENTERED_BOOK", 0, 400),
    ("ENTERED_BOOK", 0, 300),
    Some((OrderStatus::Accepted, "0", 400)),
)]
#[case::equal_updates_keep_the_later_larger_fill(
    ("ENTERED_BOOK", 0, 300),
    ("ENTERED_BOOK", 2, 300),
    Some((OrderStatus::PartiallyFilled, "2", 300)),
)]
#[case::equal_updates_keep_the_earlier_larger_fill(
    ("ENTERED_BOOK", 2, 300),
    ("ENTERED_BOOK", 0, 300),
    Some((OrderStatus::PartiallyFilled, "2", 300)),
)]
#[case::later_request_fully_executes(("ENTERED_BOOK", 0, 300), ("FULLY_EXECUTED", 5, 400), None)]
#[case::same_state(
    ("ENTERED_BOOK", 0, 300),
    ("ENTERED_BOOK", 0, 300),
    Some((OrderStatus::Accepted, "0", 300)),
)]
#[tokio::test]
async fn test_futures_orders_status_window_keeps_the_latest_state_both_requests_return(
    #[case] by_venue_order_id: (&str, u32, u64),
    #[case] by_client_order_id: (&str, u32, u64),
    #[case] expected: Option<(OrderStatus, &str, u64)>,
    #[values(false, true)] mass_status: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let held = add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID));
    mark_cached_order_pending_cancel_while_held(&cache, &held);
    // Accepted with a venue order ID, its client order ID shortens as the held order's does
    let accepted =
        add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID_OTHER_DAY));
    set_venue_order_id_on_cached_order(&cache, &accepted, "V-HELD-012");

    // Each update stamp is a millisecond within the window entry's placement second
    let updated_at = |ms: u64| format!("2026-09-12T04:05:06.{ms:03}Z");
    let (status, filled, update_ms) = by_venue_order_id;
    let (later_status, later_filled, later_update_ms) = by_client_order_id;
    state.orders_status_sequence.lock().await.extend([
        orders_status_body_updated_at(
            &[(
                "V-HELD-012",
                SHORTENED_CLIENT_ORDER_ID,
                "PI_XBTUSD",
                "buy",
                status,
                filled,
            )],
            &updated_at(update_ms),
        ),
        orders_status_body_updated_at(
            &[
                (
                    "V-HELD-011",
                    SHORTENED_CLIENT_ORDER_ID,
                    "PI_XBTUSD",
                    "buy",
                    "ENTERED_BOOK",
                    0,
                ),
                (
                    "V-HELD-012",
                    SHORTENED_CLIENT_ORDER_ID,
                    "PI_XBTUSD",
                    "buy",
                    later_status,
                    later_filled,
                ),
            ],
            &updated_at(later_update_ms),
        ),
    ]);

    let kept: Vec<(OrderStatus, Quantity, UnixNanos)> = if mass_status {
        let mass_status = client
            .generate_mass_status(None)
            .await
            .unwrap()
            .expect("mass status available");
        assert_eq!(mass_status.reports_complete(), expected.is_some());
        mass_status
            .order_reports()
            .get(&VenueOrderId::from("V-HELD-012"))
            .map(|report| (report.order_status, report.filled_qty, report.ts_last))
            .into_iter()
            .collect()
    } else {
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

        client
            .generate_order_status_reports(&cmd)
            .await
            .unwrap()
            .iter()
            .filter(|report| report.venue_order_id == VenueOrderId::from("V-HELD-012"))
            .map(|report| (report.order_status, report.filled_qty, report.ts_last))
            .collect()
    };

    // The placement stamp is the window entry's 100th millisecond
    let expected: Vec<(OrderStatus, Quantity, UnixNanos)> = expected
        .map(|(status, filled, update_ms)| {
            (
                status,
                Quantity::from(filled),
                UnixNanos::from(WINDOW_ENTRY_PLACED_NS - 100_000_000 + update_ms * 1_000_000),
            )
        })
        .into_iter()
        .collect();

    assert_eq!(kept, expected);

    // The venue-ID request ran first, the client-order-ID request last
    let body = state
        .orders_status_request_body
        .lock()
        .await
        .clone()
        .expect("orders-status request recorded");
    assert_eq!(
        body,
        format!("cliOrdIds={LONG_CLIENT_ORDER_ID}&cliOrdIds={SHORTENED_CLIENT_ORDER_ID}")
    );
}

/// A window report the mass status withholds, a fully executed one or one it cannot attribute to
/// a queried order, leaves the set incomplete; a report it keeps does not.
#[rstest]
#[case::canceled_report_kept(true, "futures-held-020", "CANCELLED", 2, true)]
#[case::fully_executed_report_withheld(true, "futures-held-020", "FULLY_EXECUTED", 1, false)]
#[case::unattributed_report_withheld(false, "futures-held-013", "ENTERED_BOOK", 0, false)]
#[tokio::test]
async fn test_futures_mass_status_marks_a_withheld_window_report_incomplete(
    #[case] has_venue_order_id: bool,
    #[case] cli_ord_id: &str,
    #[case] status: &str,
    #[case] filled: u32,
    #[case] complete: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    if has_venue_order_id {
        let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-020"));
        set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-020");
    } else {
        let order = add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID));
        mark_cached_order_pending_cancel_while_held(&cache, &order);
    }

    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
        "V-HELD-020",
        cli_ord_id,
        "PI_XBTUSD",
        "buy",
        status,
        filled,
    )]));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    assert_eq!(mass_status.reports_complete(), complete);
    assert_eq!(
        mass_status
            .order_reports()
            .contains_key(&VenueOrderId::from("V-HELD-020")),
        complete,
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_targeted_order_status_resolves_held_order_by_client_id() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    add_limit_order_to_cache(&cache, ClientOrderId::new("cli+ord&id=001"));
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_HELD_BY_CLIENT_ID.to_string());

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        Some(ClientOrderId::new("cli+ord&id=001")),
        None,
        None,
        None,
        None,
    );

    let report = client.generate_order_status_report(&cmd).await.unwrap();

    let report = report.expect("held order resolved by client order ID");
    assert_eq!(report.venue_order_id, VenueOrderId::from("V-HELD-003"));
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("cli+ord&id=001"))
    );

    // Reserved characters in the client order ID must stay inside one param
    let body = state
        .orders_status_request_body
        .lock()
        .await
        .clone()
        .expect("orders-status request recorded");
    assert_eq!(body, "cliOrdIds=cli%2Bord%26id%3D001");
}

/// Kraken Futures takes a client order ID of up to 100 characters, so the order is sent with its
/// full ID, and one past the limit is denied before it reaches the venue.
#[rstest]
#[case::default_id(LONG_CLIENT_ORDER_ID.len(), true)]
#[case::at_the_limit(100, true)]
#[case::past_the_limit(101, false)]
#[tokio::test]
async fn test_futures_submit_sends_the_full_client_order_id(
    #[case] len: usize,
    #[case] sent: bool,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let id = if len == LONG_CLIENT_ORDER_ID.len() {
        LONG_CLIENT_ORDER_ID.to_string()
    } else {
        format!("O-{}", "1".repeat(len - 2))
    };

    let client_order_id = ClientOrderId::new(&id);
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();

    if sent {
        wait_for_count(&state.submit_request_count, 1).await;
        let requests = state.command_requests.lock().await.clone();
        assert!(
            requests.iter().any(|request| {
                request.starts_with("/derivatives/api/v3/sendorder")
                    && request.contains(&format!("cliOrdId={id}"))
            }),
            "{requests:?}"
        );
    } else {
        let events =
            order_events_until_denied(&mut rx, &[client_order_id], &[client_order_id]).await;
        assert_denied_alone(&events, &[client_order_id]);
        assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 0);
    }
}

/// A list goes out whole or not at all: an open member whose client order ID is past the 100
/// characters Kraken Futures takes denies every open member before any is submitted, so a bracket
/// cannot reach the venue without a leg. A closed member is not denied, and its ID does not
/// count.
#[rstest]
#[case::open_members(None, &[0, 1])]
#[case::closed_short_member(Some(0), &[1])]
#[case::closed_long_member(Some(1), &[])]
#[tokio::test]
async fn test_futures_submit_order_list_with_a_long_client_order_id_is_denied_whole(
    #[case] closed: Option<usize>,
    #[case] denied: &[usize],
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let long_id = format!("O-{}", "1".repeat(99));

    let members = [
        add_limit_order_to_cache(&cache, ClientOrderId::new("list-member-1")),
        add_limit_order_to_cache(&cache, ClientOrderId::new(&long_id)),
    ];

    if let Some(index) = closed {
        deny_cached_order(&cache, &members[index]);
    }

    client
        .submit_order_list(submit_order_list_command(
            "OL-LONG-1",
            test_instrument_id(),
            &members,
        ))
        .unwrap();

    let ids: Vec<ClientOrderId> = members.iter().map(Order::client_order_id).collect();
    let denied: Vec<ClientOrderId> = denied.iter().map(|index| ids[*index]).collect();
    if denied.is_empty() {
        wait_for_count(&state.batch_submit_request_count, 1).await;
        let mut denials = Vec::new();

        while let Ok(event) = rx.try_recv() {
            if let ExecutionEvent::Order(OrderEventAny::Denied(event)) = event {
                denials.push(event.client_order_id);
            }
        }

        assert!(denials.is_empty(), "{denials:?}");
    } else {
        let events = order_events_until_denied(&mut rx, &ids, &denied).await;
        assert_denied_alone(&events, &denied);
        assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 0);
        assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 0);
    }
}

/// The order events of `client_order_ids`, received until each of `denied` is denied.
async fn order_events_until_denied(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    client_order_ids: &[ClientOrderId],
    denied: &[ClientOrderId],
) -> Vec<OrderEventAny> {
    let mut events: Vec<OrderEventAny> = Vec::new();

    let all_denied = |events: &[OrderEventAny]| {
        denied.iter().all(|id| {
            events.iter().any(|event| {
                matches!(event, OrderEventAny::Denied(_)) && event.client_order_id() == *id
            })
        })
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        while !all_denied(&events) {
            let event = rx.recv().await.expect("Execution event channel closed");
            if let ExecutionEvent::Order(event) = event
                && client_order_ids.contains(&event.client_order_id())
            {
                events.push(event);
            }
        }
    })
    .await
    .expect("Timed out waiting for the denials");

    events
}

/// Asserts `events` are one denial for the client order ID length per order in `denied`, in order,
/// and nothing else.
fn assert_denied_alone(events: &[OrderEventAny], denied: &[ClientOrderId]) {
    let received: Vec<ClientOrderId> = events
        .iter()
        .map(|event| match event {
            OrderEventAny::Denied(event) => {
                assert!(event.reason.contains("at most 100 characters"), "{event:?}");
                event.client_order_id
            }
            other => panic!("Expected only OrderDenied events, was {other:?}"),
        })
        .collect();

    assert_eq!(received, denied);
}

/// Denies the cached order, closing it.
fn deny_cached_order(cache: &Rc<RefCell<Cache>>, order: &OrderAny) {
    let denied = OrderDenied::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        "closed before the list is sent".into(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Denied(denied))
        .unwrap();
}

/// `query_order` names the report by the cached order its venue order ID indexes, so a command
/// whose venue order ID belongs to another cached order cannot pass that order off as the queried
/// one.
#[rstest]
#[tokio::test]
async fn test_futures_query_order_names_the_report_by_the_cached_order() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let owner = add_limit_order_to_cache(&cache, ClientOrderId::new("query-owner-1"));
    set_venue_order_id_on_cached_order(&cache, &owner, "V-OWNED-1");
    add_limit_order_to_cache(&cache, ClientOrderId::new("query-other-1"));
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-OWNED-1", "PI_XBTUSD"));

    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            None,
            test_strategy_id(),
            test_instrument_id(),
            ClientOrderId::new("query-other-1"),
            Some(VenueOrderId::from("V-OWNED-1")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        panic!("expected an order status report, received {event:?}");
    };

    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("query-owner-1"))
    );
}

/// The form fields of the first recorded command request to `path`, sorted, without the nonce.
async fn recorded_command_fields(state: &TestServerState, path: &str) -> Vec<(String, String)> {
    let requests = state.command_requests.lock().await;
    let request = requests
        .iter()
        .find(|request| request.starts_with(path))
        .expect("the command request is recorded");

    let mut fields: Vec<(String, String)> = request
        .split_whitespace()
        .skip(1)
        .flat_map(|part| part.split('&'))
        .filter_map(|pair| pair.split_once('='))
        .filter(|(key, _)| *key != "nonce")
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    fields.sort();
    fields
}

fn stop_limit_modify_command(
    order: &OrderAny,
    quantity: Option<&str>,
    price: Option<&str>,
    trigger_price: Option<&str>,
) -> ModifyOrder {
    ModifyOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("V-1")),
        quantity.map(Quantity::from),
        price.map(Price::from),
        trigger_price.map(Price::from),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn add_stop_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .price(Price::from("47500"))
        .trigger_price(Price::from("47600"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    order
}

/// A modify's new trigger price reaches Kraken Futures as the edit's `stopPrice`, beside any new
/// size or limit price, and a modify without one sends none.
#[rstest]
#[case::trigger_only(None, None, Some("48000"), &[("orderId", "V-1"), ("stopPrice", "48000")])]
#[case::price_and_trigger(
    None,
    Some("47900"),
    Some("48000"),
    &[("limitPrice", "47900"), ("orderId", "V-1"), ("stopPrice", "48000")]
)]
#[case::quantity_and_trigger(
    Some("2"),
    None,
    Some("48000"),
    &[("orderId", "V-1"), ("qtyMode", "ABSOLUTE"), ("size", "2"), ("stopPrice", "48000")]
)]
#[case::price_only(None, Some("47900"), None, &[("limitPrice", "47900"), ("orderId", "V-1")])]
#[tokio::test]
async fn test_futures_modify_sends_trigger_price_as_stop_price(
    #[case] quantity: Option<&str>,
    #[case] price: Option<&str>,
    #[case] trigger_price: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order =
        add_stop_limit_order_to_cache(&cache, ClientOrderId::new("futures-modify-trigger-001"));

    client
        .modify_order(stop_limit_modify_command(
            &order,
            quantity,
            price,
            trigger_price,
        ))
        .unwrap();

    wait_for_count(&state.modify_request_count, 1).await;
    let fields = recorded_command_fields(&state, "/derivatives/api/v3/editorder").await;
    let expected: Vec<(String, String)> = expected
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    assert_eq!(fields, expected);
}

/// Adds a Spot sell of 0.1 BTC/USDT of `order_type` to the cache with `trigger_price`, created by
/// reconciliation when `reconciliation` is set. A stop-limit has limit 47500, and a trailing stop
/// trails 100 behind the market, a trailing-stop-limit with limit 47500 and limit offset 10.
fn add_spot_conditional_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    order_type: OrderType,
    trigger_price: Option<&str>,
    reconciliation: bool,
    venue_order_id: Option<&str>,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_spot_instrument_id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.1"));

    if let Some(trigger_price) = trigger_price {
        builder.trigger_price(Price::from(trigger_price));
    }

    if matches!(
        order_type,
        OrderType::StopLimit | OrderType::TrailingStopLimit
    ) {
        builder.price(Price::from("47500"));
    }

    if matches!(
        order_type,
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
    ) {
        builder
            .trailing_offset(dec!(100))
            .trailing_offset_type(TrailingOffsetType::Price);
    }

    if order_type == OrderType::TrailingStopLimit {
        builder.limit_offset(dec!(10));
    }

    let mut order = builder.build();
    if reconciliation {
        let mut init = order.init_event().clone();
        init.reconciliation = true;
        order = OrderAny::from_events(vec![OrderEventAny::Initialized(init)]).unwrap();
    }

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if let Some(venue_order_id) = venue_order_id {
        set_venue_order_id_on_cached_order(cache, &order, venue_order_id);
    }

    order
}

/// A Spot REST amend sends a modify's trigger price as `trigger_price`, beside any new quantity
/// or limit price, and a modify without one sends none. A trailing stop's modify that restates its
/// trigger leaves it out, while an order that cannot trail at Kraken keeps a restated one.
#[rstest]
#[case::stop_limit_trigger_only(
    OrderType::StopLimit,
    false,
    None,
    None,
    Some("48000"),
    &[("trigger_price", "48000"), ("txid", "V-1")]
)]
#[case::stop_limit_price_and_trigger(
    OrderType::StopLimit,
    false,
    None,
    Some("47900"),
    Some("48000"),
    &[("limit_price", "47900"), ("trigger_price", "48000"), ("txid", "V-1")]
)]
#[case::stop_limit_quantity_and_trigger(
    OrderType::StopLimit,
    false,
    Some("0.2"),
    None,
    Some("48000"),
    &[("order_qty", "0.2"), ("trigger_price", "48000"), ("txid", "V-1")]
)]
#[case::stop_limit_quantity_with_restated_trigger(
    OrderType::StopLimit,
    false,
    Some("0.2"),
    None,
    Some("47600"),
    &[("order_qty", "0.2"), ("trigger_price", "47600"), ("txid", "V-1")]
)]
#[case::stop_limit_price_only(
    OrderType::StopLimit,
    false,
    None,
    Some("47900"),
    None,
    &[("limit_price", "47900"), ("txid", "V-1")]
)]
#[case::stop_market_trigger_only(
    OrderType::StopMarket,
    false,
    None,
    None,
    Some("48000"),
    &[("trigger_price", "48000"), ("txid", "V-1")]
)]
#[case::trailing_stop_quantity_only(
    OrderType::TrailingStopMarket,
    false,
    Some("0.2"),
    None,
    None,
    &[("order_qty", "0.2"), ("txid", "V-1")]
)]
#[case::trailing_stop_quantity_with_restated_trigger(
    OrderType::TrailingStopMarket,
    false,
    Some("0.2"),
    None,
    Some("47600"),
    &[("order_qty", "0.2"), ("txid", "V-1")]
)]
#[case::reconciled_take_profit_quantity_with_restated_trigger(
    OrderType::MarketIfTouched,
    true,
    Some("0.2"),
    None,
    Some("47600"),
    &[("order_qty", "0.2"), ("trigger_price", "47600"), ("txid", "V-1")]
)]
#[tokio::test]
async fn test_spot_rest_modify_sends_trigger_price(
    #[case] order_type: OrderType,
    #[case] reconciliation: bool,
    #[case] quantity: Option<&str>,
    #[case] price: Option<&str>,
    #[case] trigger_price: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let (client, _rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let order = add_spot_conditional_order_to_cache(
        &cache,
        ClientOrderId::new("spot-modify-trigger-001"),
        order_type,
        Some("47600"),
        reconciliation,
        Some("V-1"),
    );

    client
        .modify_order(stop_limit_modify_command(
            &order,
            quantity,
            price,
            trigger_price,
        ))
        .unwrap();

    wait_for_count(&state.modify_request_count, 1).await;
    let fields = recorded_command_fields(&state, "/0/private/AmendOrder").await;
    let expected: Vec<(String, String)> = expected
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    assert_eq!(fields, expected);
}

/// Kraken holds a trailing stop's trigger at an offset from the market, so a modify that moves
/// one's trigger, or names one where none is known, is denied before either route sends it.
#[rstest]
#[case::trailing_stop_over_rest(OrderType::TrailingStopMarket, Some("47600"), false)]
#[case::trailing_stop_limit_over_rest(OrderType::TrailingStopLimit, Some("47600"), false)]
#[case::trailing_stop_over_websocket(OrderType::TrailingStopMarket, Some("47600"), true)]
#[case::trailing_stop_without_known_trigger(OrderType::TrailingStopMarket, None, false)]
#[tokio::test]
async fn test_spot_modify_denies_a_trailing_stop_trigger(
    #[case] order_type: OrderType,
    #[case] known_trigger: Option<&str>,
    #[case] use_ws_trade: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = use_ws_trade);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::new("spot-modify-trailing-001");
    let order = add_spot_conditional_order_to_cache(
        &cache,
        client_order_id,
        order_type,
        known_trigger,
        false,
        Some("V-1"),
    );

    let modify = stop_limit_modify_command(&order, None, None, Some("48000"));
    let command_id = modify.command_id;
    client.modify_order(modify).unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
        panic!("Expected ModifyDenied, was {event:?}");
    };

    assert_eq!(
        (
            denied.client_order_id,
            denied.reason.as_str(),
            denied.causation_id
        ),
        (
            client_order_id,
            "A Kraken Spot trailing stop's trigger is an offset, not an absolute price",
            Some(command_id),
        ),
    );
    assert_no_order_event_matching(&mut rx, |_| true).await;
    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
    assert!(state.ws_amend_requests.lock().unwrap().is_empty());
}

/// A stop-market or stop-limit order reconciliation created, whose Kraken type the client has not
/// recorded, may be a Kraken trailing stop. A resize that restates its trigger keeps the new
/// quantity and leaves the trigger out, so no absolute trigger can reach a trailing order.
#[rstest]
#[case::trailing_stop(KrakenOrderType::TrailingStop)]
#[case::trailing_stop_limit(KrakenOrderType::TrailingStopLimit)]
#[tokio::test]
async fn test_spot_rest_resize_of_an_unrecorded_reconciled_stop_leaves_its_trigger_out(
    #[case] kraken_order_type: KrakenOrderType,
) {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let order = add_spot_conditional_order_to_cache(
        &cache,
        ClientOrderId::new("spot-unrecorded-stop"),
        OrderType::from(kraken_order_type),
        Some("47600"),
        true,
        Some("V-1"),
    );

    client
        .modify_order(stop_limit_modify_command(
            &order,
            Some("0.2"),
            None,
            Some("47600"),
        ))
        .unwrap();

    wait_for_count(&state.modify_request_count, 1).await;
    assert_eq!(
        recorded_command_fields(&state, "/0/private/AmendOrder").await,
        vec![
            ("order_qty".to_string(), "0.2".to_string()),
            ("txid".to_string(), "V-1".to_string()),
        ],
    );
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::ModifyDenied(_))
    })
    .await;
}

/// A modify whose only field restates the trigger of an order that may be a Kraken trailing stop
/// has nothing left to amend, so it is denied with its command ID and nothing is sent.
#[rstest]
#[case::held_as_trailing_stop_over_rest(OrderType::TrailingStopMarket, false, false)]
#[case::unrecorded_reconciled_stop_over_websocket(
    OrderType::from(KrakenOrderType::TrailingStop),
    true,
    true
)]
#[tokio::test]
async fn test_spot_modify_denies_an_amend_left_with_nothing_to_change(
    #[case] order_type: OrderType,
    #[case] reconciliation: bool,
    #[case] use_ws_trade: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = use_ws_trade);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::new("spot-modify-nothing-001");
    let order = add_spot_conditional_order_to_cache(
        &cache,
        client_order_id,
        order_type,
        Some("47600"),
        reconciliation,
        Some("V-1"),
    );

    let modify = stop_limit_modify_command(&order, None, None, Some("47600"));
    let command_id = modify.command_id;
    client.modify_order(modify).unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
        panic!("Expected ModifyDenied, was {event:?}");
    };

    assert_eq!(
        (
            denied.client_order_id,
            denied.reason.as_str(),
            denied.causation_id
        ),
        (
            client_order_id,
            "Kraken Spot amend has nothing to change: the trigger is unchanged",
            Some(command_id),
        ),
    );
    assert_no_order_event_matching(&mut rx, |_| true).await;
    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
    assert!(state.ws_amend_requests.lock().unwrap().is_empty());
}

/// Over the WebSocket amend too, a modify that restates a trailing stop's trigger goes out
/// without it, as does one on a reconciled stop whose Kraken type is unrecorded.
#[rstest]
#[case::held_as_trailing_stop(OrderType::TrailingStopMarket, false)]
#[case::unrecorded_reconciled_stop(OrderType::from(KrakenOrderType::TrailingStop), true)]
#[tokio::test]
async fn test_spot_ws_modify_leaves_a_restated_trailing_stop_trigger_out(
    #[case] order_type: OrderType,
    #[case] reconciliation: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = true);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    let order = add_spot_conditional_order_to_cache(
        &cache,
        ClientOrderId::new("spot-modify-trailing-002"),
        order_type,
        Some("47600"),
        reconciliation,
        Some("V-1"),
    );

    client
        .modify_order(stop_limit_modify_command(
            &order,
            Some("0.2"),
            None,
            Some("47600"),
        ))
        .unwrap();

    wait_until_async(
        || async { !state.ws_amend_requests.lock().unwrap().is_empty() },
        Duration::from_secs(5),
    )
    .await;
    let requests = state.ws_amend_requests.lock().unwrap().clone();
    let mut fields: Vec<&str> = requests[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["order_id", "order_qty"]);
    assert_eq!(requests[0]["order_id"], json!("V-1"));
    assert_eq!(requests.len(), 1);
    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::unbound_rest(
    false,
    None,
    None,
    "Cannot amend the trigger without a Kraken Spot venue order ID"
)]
#[case::unbound_websocket(
    true,
    None,
    None,
    "Cannot amend the trigger without a Kraken Spot venue order ID"
)]
#[case::mismatched_rest(
    false,
    Some("V-1"),
    Some("V-OTHER"),
    "Cannot tell whether this Kraken Spot stop is a trailing stop"
)]
#[case::mismatched_websocket(
    true,
    Some("V-1"),
    Some("V-OTHER"),
    "Cannot tell whether this Kraken Spot stop is a trailing stop"
)]
#[tokio::test]
async fn test_spot_modify_denies_absolute_trigger_without_matching_venue_order_id(
    #[case] use_ws_trade: bool,
    #[case] cached_venue_id: Option<&str>,
    #[case] requested_venue_id: Option<&str>,
    #[case] reason: &str,
) {
    let (client, mut rx, cache, state) = recovered_spot_client(use_ws_trade).await;
    let order = add_spot_conditional_order_to_cache(
        &cache,
        ClientOrderId::from("O-20260516-120000-001-001-1"),
        OrderType::StopLimit,
        Some("47600"),
        false,
        cached_venue_id,
    );

    let mut modify = stop_limit_modify_command(&order, None, None, Some("48000"));
    modify.venue_order_id = requested_venue_id.map(VenueOrderId::from);
    let command_id = modify.command_id;
    client.modify_order(modify).unwrap();
    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
        panic!("Expected ModifyDenied, was {event:?}");
    };

    assert_eq!(
        (
            denied.client_order_id,
            denied.venue_order_id,
            denied.reason.as_str(),
            denied.causation_id
        ),
        (
            order.client_order_id(),
            requested_venue_id.map(VenueOrderId::from),
            reason,
            Some(command_id),
        ),
    );
    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
    assert!(state.ws_amend_requests.lock().unwrap().is_empty());
}

/// A REST amend sends a tracked stop's new trigger and limit, and the `amended` frame in which
/// Kraken states them moves the order's trigger and limit with it.
#[rstest]
#[case::static_unit(true)]
#[case::missing_unit(false)]
#[tokio::test]
async fn test_spot_rest_trigger_amend_reaches_the_order_through_its_amended_frame(
    #[case] states_unit: bool,
) {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new("spot-rest-amend");
    let order = add_spot_conditional_order_to_cache(
        &cache,
        client_order_id,
        OrderType::StopLimit,
        Some("47600"),
        false,
        None,
    );

    let frame = |data: Value| {
        json!({"channel": "executions", "type": "update", "data": [data]}).to_string()
    };

    client.submit_order(submit_order_command(&order)).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;
    state
        .ws_message_tx
        .send(frame(json!({
            "order_id": "S-SUBMIT",
            "cl_ord_id": client_order_id.as_str(),
            "exec_type": "new",
            "order_status": "new",
            "symbol": "BTC/USDT",
            "timestamp": "2026-04-11T00:00:01.000000Z",
        })))
        .unwrap();
    recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_)))
    })
    .await;

    set_venue_order_id_on_cached_order(&cache, &order, "S-SUBMIT");
    let mut modify = stop_limit_modify_command(&order, Some("0.2"), Some("47900"), Some("48000"));
    modify.venue_order_id = Some(VenueOrderId::from("S-SUBMIT"));
    client.modify_order(modify).unwrap();
    wait_for_count(&state.modify_request_count, 1).await;

    // The venue applies what the amend sent and states it in the frame
    let sent = recorded_command_fields(&state, "/0/private/AmendOrder").await;
    let sent_price = |key: &str| {
        sent.iter()
            .find(|(field, _)| field == key)
            .map(|(_, value)| value.parse::<f64>().unwrap())
    };

    let mut amended = json!({
        "order_id": "S-SUBMIT",
        "exec_type": "amended",
        "order_status": "new",
        "order_qty": 0.2,
        "timestamp": "2026-04-11T00:00:02.000000Z",
    });

    if let Some(limit_price) = sent_price("limit_price") {
        amended["limit_price"] = json!(limit_price);
    }

    if let Some(trigger_price) = sent_price("trigger_price") {
        amended["triggers"] = json!({"reference": "last", "price": trigger_price});
        if states_unit {
            amended["triggers"]["price_type"] = json!("static");
        }
    }

    state.ws_message_tx.send(frame(amended)).unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_)))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = event else {
        panic!("Expected OrderUpdated, was {event:?}");
    };

    assert_eq!(
        (
            updated.client_order_id,
            updated.quantity,
            updated.trigger_price.map(|price| price.as_decimal()),
            updated.price.map(|price| price.as_decimal()),
        ),
        (
            client_order_id,
            Quantity::from("0.2"),
            Some(dec!(48000)),
            Some(dec!(47900))
        ),
    );
}

/// Captured fixed stop-loss on USDC/EUR, triggering at 1.3402, in `http_open_orders_conditional.json`.
const RECOVERED_FIXED_STOP: &str = "OCAP02-STOPL-000002";
/// Captured trailing stop on USDC/EUR, trailing at `+50%` with its trigger at 1.3402, in
/// `http_open_orders_conditional.json`.
const RECOVERED_TRAILING_STOP: &str = "OCAP06-TRAIL-000006";

/// A Spot client whose startup mass status read the captured untriggered conditional orders, so it
/// recorded each one's Kraken type.
async fn recovered_spot_client(
    use_ws_trade: bool,
) -> (
    KrakenSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    TestServerState,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.spot_open_orders_json.lock().await =
        Some(load_test_data("http_open_orders_conditional.json"));
    let (mut client, rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = use_ws_trade);
    add_test_spot_account_to_cache(&cache);
    connect_and_generate_mass_status(&mut client).await.unwrap();
    (client, rx, cache, state)
}

/// The order reconciliation creates from a 5 USDC buy `venue_order_id` triggering at 1.3402: a
/// stop-market order, or a stop-limit one with limit 1.3500, whose client order ID is its venue
/// order ID.
fn recovered_stop(venue_order_id: &str, order_type: OrderType) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(test_trader_id())
        .strategy_id(StrategyId::from("EXTERNAL"))
        .instrument_id(InstrumentId::from("USDC/EUR.KRAKEN"))
        .client_order_id(ClientOrderId::new(venue_order_id))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("5.00000000"))
        .trigger_price(Price::from("1.3402"));

    if order_type == OrderType::StopLimit {
        builder.price(Price::from("1.3500"));
    }

    builder.build()
}

/// Adds `order` to the cache as reconciliation creates it, accepted under `venue_order_id` when
/// one is given.
fn add_reconciled_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    venue_order_id: Option<&str>,
) -> OrderAny {
    let mut init = order.init_event().clone();
    init.reconciliation = true;
    let order = OrderAny::from_events(vec![OrderEventAny::Initialized(init)]).unwrap();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if let Some(venue_order_id) = venue_order_id {
        set_venue_order_id_on_cached_order(cache, &order, venue_order_id);
    }

    cache
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone()
}

/// Adds the accepted stop-market order reconciliation creates from `venue_order_id`.
fn add_recovered_stop_to_cache(cache: &Rc<RefCell<Cache>>, venue_order_id: &str) -> OrderAny {
    add_reconciled_order_to_cache(
        cache,
        &recovered_stop(venue_order_id, OrderType::StopMarket),
        Some(venue_order_id),
    )
}

fn recovered_modify(order: &OrderAny, quantity: Option<&str>, trigger: &str) -> ModifyOrder {
    let mut modify = stop_limit_modify_command(order, quantity, None, Some(trigger));
    modify.venue_order_id = order.venue_order_id();
    modify
}

/// The form fields of every recorded command request to `path`, each sorted, without the nonce.
async fn recorded_command_requests(
    state: &TestServerState,
    path: &str,
) -> Vec<Vec<(String, String)>> {
    let requests = state.command_requests.lock().await;
    requests
        .iter()
        .filter(|request| request.starts_with(path))
        .map(|request| {
            let mut fields: Vec<(String, String)> = request
                .split_whitespace()
                .skip(1)
                .flat_map(|part| part.split('&'))
                .filter_map(|pair| pair.split_once('='))
                .filter(|(key, _)| *key != "nonce")
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            fields.sort();
            fields
        })
        .collect()
}

fn owned_fields(fields: &[(&str, &str)]) -> Vec<(String, String)> {
    fields
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

/// The `trigger_price` and `order_qty` of each WebSocket `amend_order` the server received.
fn ws_amend_terms(state: &TestServerState) -> Vec<(Option<Decimal>, Option<Decimal>)> {
    let decimal = |params: &Value, key: &str| {
        params.get(key).map(|value| {
            value
                .to_string()
                .trim_matches('"')
                .parse::<Decimal>()
                .unwrap()
        })
    };

    state
        .ws_amend_requests
        .lock()
        .unwrap()
        .iter()
        .map(|params| {
            (
                decimal(params, "trigger_price"),
                decimal(params, "order_qty"),
            )
        })
        .collect()
}

/// A stop recovered through reconciliation whose Kraken order is a fixed stop sends a restated
/// trigger as given. A resize that restores the trigger an amend still in flight moves therefore
/// keeps it, rather than leaving the stop at the moved trigger.
#[rstest]
#[case::over_rest(false)]
#[case::over_websocket(true)]
#[tokio::test]
async fn test_spot_modify_of_a_recovered_fixed_stop_sends_a_restated_trigger(
    #[case] use_ws_trade: bool,
) {
    let (client, mut rx, cache, state) = recovered_spot_client(use_ws_trade).await;
    let order = add_recovered_stop_to_cache(&cache, RECOVERED_FIXED_STOP);

    let mut first = recovered_modify(&order, None, "1.4000");
    first.venue_order_id = None;
    client.modify_order(first).unwrap();
    client
        .modify_order(recovered_modify(&order, Some("6"), "1.3402"))
        .unwrap();

    if use_ws_trade {
        wait_until_async(
            || async { state.ws_amend_requests.lock().unwrap().len() >= 2 },
            Duration::from_secs(5),
        )
        .await;
        let requests = state.ws_amend_requests.lock().unwrap().clone();
        assert_eq!(
            requests
                .iter()
                .map(|request| &request["order_id"])
                .collect::<Vec<_>>(),
            [&json!(RECOVERED_FIXED_STOP), &json!(RECOVERED_FIXED_STOP)],
        );
        assert!(
            requests
                .iter()
                .all(|request| request.get("cl_ord_id").is_none())
        );
        assert_eq!(
            ws_amend_terms(&state),
            vec![(Some(dec!(1.4)), None), (Some(dec!(1.3402)), Some(dec!(6))),],
        );
        assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
    } else {
        wait_for_count(&state.modify_request_count, 2).await;
        // Each REST amend is its own task, so the two can arrive in either order
        let mut requests = recorded_command_requests(&state, "/0/private/AmendOrder").await;
        requests.sort();
        assert_eq!(
            requests,
            vec![
                owned_fields(&[
                    ("order_qty", "6"),
                    ("trigger_price", "1.3402"),
                    ("txid", RECOVERED_FIXED_STOP),
                ]),
                owned_fields(&[("trigger_price", "1.4000"), ("txid", RECOVERED_FIXED_STOP)]),
            ],
        );
    }

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::ModifyDenied(_))
    })
    .await;
}

/// A stop recovered through reconciliation whose Kraken order is a trailing stop takes no
/// absolute trigger: a moved trigger is denied with nothing sent on either route, a resize that
/// restates the trigger goes out without it, and a restated trigger alone changes nothing.
#[rstest]
#[case::moved_over_rest(
    false,
    true,
    None,
    "1.3000",
    Some("A Kraken Spot trailing stop's trigger is an offset, not an absolute price"),
    &[]
)]
#[case::moved_over_websocket(
    true,
    true,
    None,
    "1.3000",
    Some("A Kraken Spot trailing stop's trigger is an offset, not an absolute price"),
    &[]
)]
#[case::uncached_over_rest(
    false,
    false,
    Some("6"),
    "1.3000",
    Some("A Kraken Spot trailing stop's trigger is an offset, not an absolute price"),
    &[]
)]
#[case::uncached_over_websocket(
    true,
    false,
    Some("6"),
    "1.3000",
    Some("A Kraken Spot trailing stop's trigger is an offset, not an absolute price"),
    &[]
)]
#[case::restated_with_a_resize(
    false,
    true,
    Some("6"),
    "1.3402",
    None,
    &[("order_qty", "6"), ("txid", RECOVERED_TRAILING_STOP)]
)]
#[case::restated_alone(
    false,
    true,
    None,
    "1.3402",
    Some("Kraken Spot amend has nothing to change: the trigger is unchanged"),
    &[]
)]
#[tokio::test]
async fn test_spot_modify_of_a_recovered_trailing_stop_sends_no_absolute_trigger(
    #[case] use_ws_trade: bool,
    #[case] cache_order: bool,
    #[case] quantity: Option<&str>,
    #[case] trigger: &str,
    #[case] denial: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let (client, mut rx, cache, state) = recovered_spot_client(use_ws_trade).await;
    let order = if cache_order {
        add_recovered_stop_to_cache(&cache, RECOVERED_TRAILING_STOP)
    } else {
        recovered_stop(RECOVERED_TRAILING_STOP, OrderType::StopMarket)
    };

    let mut modify = recovered_modify(&order, quantity, trigger);
    modify.venue_order_id = Some(VenueOrderId::from(RECOVERED_TRAILING_STOP));
    let command_id = modify.command_id;
    client.modify_order(modify).unwrap();

    if let Some(reason) = denial {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_)))
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
            panic!("Expected ModifyDenied, was {event:?}");
        };

        assert_eq!(
            (denied.reason.as_str(), denied.causation_id),
            (reason, Some(command_id)),
        );
        assert_no_order_event_matching(&mut rx, |_| true).await;
        assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
        assert!(state.ws_amend_requests.lock().unwrap().is_empty());
    } else {
        wait_for_count(&state.modify_request_count, 1).await;
        assert_eq!(
            recorded_command_fields(&state, "/0/private/AmendOrder").await,
            owned_fields(expected),
        );
    }
}

/// A stop the executions stream reported as a Kraken trailing stop takes no absolute trigger
/// either, once reconciliation holds it as a stop-market or stop-limit order.
#[rstest]
#[case::trailing_stop("trailing-stop", OrderType::StopMarket)]
#[case::trailing_stop_limit("trailing-stop-limit", OrderType::StopLimit)]
#[tokio::test]
async fn test_spot_modify_of_a_stream_reported_trailing_stop_sends_no_absolute_trigger(
    #[case] kraken_order_type: &str,
    #[case] order_type: OrderType,
) {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    let venue_order_id = "OWSTRL-AAAAA-000001";
    state
        .ws_message_tx
        .send(
            json!({"channel": "executions", "type": "update", "data": [{
                "order_id": venue_order_id,
                "symbol": "USDC/EUR",
                "side": "buy",
                "order_type": kraken_order_type,
                "exec_type": "pending_new",
                "order_status": "pending_new",
                "order_qty": 5.0,
                "time_in_force": "GTC",
                "triggers": {"reference": "last", "price": 50.0, "price_type": "pct"},
                "timestamp": "2026-10-13T00:00:00.000000Z",
            }]})
            .to_string(),
        )
        .unwrap();
    recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;
    let order = add_reconciled_order_to_cache(
        &cache,
        &recovered_stop(venue_order_id, order_type),
        Some(venue_order_id),
    );

    client
        .modify_order(recovered_modify(&order, None, "1.3000"))
        .unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_)))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
        panic!("Expected ModifyDenied, was {event:?}");
    };

    assert_eq!(
        denied.reason.as_str(),
        "A Kraken Spot trailing stop's trigger is an offset, not an absolute price",
    );
    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
}

/// A stop reconciliation created whose Kraken type the client never read may trail or not. A
/// modify that moves its trigger is denied, while a resize that restates the trigger, or names
/// none, goes out without a trigger.
#[rstest]
#[case::moved(
    true,
    None,
    Some("1.3000"),
    Some("Cannot tell whether this Kraken Spot stop is a trailing stop"),
    &[]
)]
#[case::uncached_moved(
    false,
    None,
    Some("1.3000"),
    Some("Cannot tell whether this Kraken Spot stop is a trailing stop"),
    &[]
)]
#[case::restated_with_a_resize(
    true,
    Some("6"),
    Some("1.3402"),
    None,
    &[("order_qty", "6"), ("txid", RECOVERED_FIXED_STOP)]
)]
#[case::resize_alone(
    true,
    Some("6"),
    None,
    None,
    &[("order_qty", "6"), ("txid", RECOVERED_FIXED_STOP)]
)]
#[tokio::test]
async fn test_spot_modify_of_an_unrecorded_reconciled_stop_sends_no_moved_trigger(
    #[case] cache_order: bool,
    #[case] quantity: Option<&str>,
    #[case] trigger: Option<&str>,
    #[case] denial: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    let order = if cache_order {
        add_recovered_stop_to_cache(&cache, RECOVERED_FIXED_STOP)
    } else {
        recovered_stop(RECOVERED_FIXED_STOP, OrderType::StopMarket)
    };

    let mut modify = stop_limit_modify_command(&order, quantity, None, trigger);
    modify.venue_order_id = Some(VenueOrderId::from(RECOVERED_FIXED_STOP));
    let command_id = modify.command_id;
    client.modify_order(modify).unwrap();

    if let Some(reason) = denial {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyDenied(_)))
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = event else {
            panic!("Expected ModifyDenied, was {event:?}");
        };

        assert_eq!(
            (denied.reason.as_str(), denied.causation_id),
            (reason, Some(command_id)),
        );
        assert_no_order_event_matching(&mut rx, |_| true).await;
        assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 0);
    } else {
        wait_for_count(&state.modify_request_count, 1).await;
        assert_eq!(
            recorded_command_fields(&state, "/0/private/AmendOrder").await,
            owned_fields(expected),
        );
    }
}

/// The REST read that records an order's Kraken type.
enum RecordingRead {
    OpenOrderReports,
    Lookup,
    QueryOrder,
}

/// Each REST read of the open orders records their Kraken types, so a fixed stop it read keeps a
/// restated trigger in a resize.
#[rstest]
#[case::open_order_reports(RecordingRead::OpenOrderReports)]
#[case::lookup(RecordingRead::Lookup)]
#[case::query_order(RecordingRead::QueryOrder)]
#[tokio::test]
async fn test_spot_rest_open_order_reads_record_the_kraken_type(#[case] read: RecordingRead) {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;
    *state.spot_open_orders_json.lock().await =
        Some(load_test_data("http_open_orders_conditional.json"));
    let order = add_recovered_stop_to_cache(&cache, RECOVERED_FIXED_STOP);
    let instrument_id = order.instrument_id();
    let venue_order_id = VenueOrderId::from(RECOVERED_FIXED_STOP);

    match read {
        RecordingRead::OpenOrderReports => {
            client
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
        }
        RecordingRead::Lookup => {
            client
                .generate_order_status_report(&GenerateOrderStatusReport::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    Some(instrument_id),
                    None,
                    Some(venue_order_id),
                    None,
                    None,
                    None,
                ))
                .await
                .unwrap()
                .expect("the order is reported");
        }
        RecordingRead::QueryOrder => {
            client
                .query_order(QueryOrder::new(
                    test_trader_id(),
                    None,
                    order.strategy_id(),
                    instrument_id,
                    order.client_order_id(),
                    Some(venue_order_id),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;
        }
    }

    client
        .modify_order(recovered_modify(&order, Some("6"), "1.3402"))
        .unwrap();

    wait_for_count(&state.modify_request_count, 1).await;
    assert_eq!(
        recorded_command_fields(&state, "/0/private/AmendOrder").await,
        owned_fields(&[
            ("order_qty", "6"),
            ("trigger_price", "1.3402"),
            ("txid", RECOVERED_FIXED_STOP),
        ]),
    );
}

/// A cancel or edit names the order by one identifier: its venue order ID when known, else its
/// full client order ID. An order sent with a shortened client order ID is held under that form,
/// so its full ID beside the venue order ID could name no order.
#[rstest]
#[case::cancel_with_venue_order_id(false, true)]
#[case::cancel_without_venue_order_id(false, false)]
#[case::modify_with_venue_order_id(true, true)]
#[case::modify_without_venue_order_id(true, false)]
#[tokio::test]
async fn test_futures_cancel_and_modify_name_the_order_by_one_identifier(
    #[case] modify: bool,
    #[case] with_venue_order_id: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new(LONG_CLIENT_ORDER_ID);
    let order = add_limit_order_to_cache(&cache, client_order_id);
    let venue_order_id = with_venue_order_id.then(|| VenueOrderId::from("V-ONE-ID-1"));

    if modify {
        let mut cmd = modify_order_command(&order, VenueOrderId::from("V-ONE-ID-1"));
        cmd.venue_order_id = venue_order_id;
        client.modify_order(cmd).unwrap();
    } else {
        let mut cmd = cancel_order_command(client_order_id, VenueOrderId::from("V-ONE-ID-1"));
        cmd.venue_order_id = venue_order_id;
        client.cancel_order(cmd).unwrap();
    }

    let (path, request_count) = if modify {
        ("/derivatives/api/v3/editorder", &state.modify_request_count)
    } else {
        (
            "/derivatives/api/v3/cancelorder",
            &state.cancel_request_count,
        )
    };

    wait_for_count(request_count, 1).await;
    let request = state
        .command_requests
        .lock()
        .await
        .iter()
        .find(|request| request.starts_with(path))
        .expect("the command request is recorded")
        .clone();

    let names_venue_order_id = request.contains("V-ONE-ID-1");
    let names_client_order_id = request.contains(&format!("cliOrdId={LONG_CLIENT_ORDER_ID}"));
    assert_eq!(
        (names_venue_order_id, names_client_order_id),
        (with_venue_order_id, !with_venue_order_id),
        "{request}"
    );
}

/// The single-order query takes the row carrying the order's venue order ID when that is known.
/// Otherwise a row is the order's when it echoes the client order ID, in full or in the shortened
/// form the venue holds an order sent with one under, on the order's instrument and side and
/// placed no more than the clock skew allowance before its creation, a fill's execution standing
/// in for its placement; an older row sharing the ID, one on another instrument or side, or one
/// the cache indexes for another order, even one whose full ID is this order's shortened one, is
/// another order, while one it indexes for this order fits even before the order carries that
/// venue order ID. With the venue order ID unknown, one read's rows or fills of two venue orders
/// that can be the order leave the answer open, as does a row of a venue order the cache indexes
/// for no order, or with no row such a fill, that another cached order sent without a venue order
/// ID, holding its echo as its full ID, can be by its instrument, side and creation; with it known,
/// so does a row or fill of another venue order that can be the order when no row or fill carries
/// the ID. Either way the query fails and reconciliation defers.
#[rstest]
#[case::venue_order_id_row_wins(
    true,
    LookupRow::HistoryOfAnother(LONG_CLIENT_ORDER_ID),
    false,
    Ok(Some("V-OWN-1"))
)]
#[case::full_id_row_without_venue_order_id(
    false,
    LookupRow::HistoryOfAnother(LONG_CLIENT_ORDER_ID),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::shortened_history_row(
    false,
    LookupRow::HistoryOfAnother(SHORTENED_CLIENT_ORDER_ID),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::shortened_window_row(
    false,
    LookupRow::Window(SHORTENED_CLIENT_ORDER_ID),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::shortened_fill(
    false,
    LookupRow::Fill(SHORTENED_CLIENT_ORDER_ID),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::older_history_row(
    false,
    LookupRow::HistoryOfAnother(SHORTENED_CLIENT_ORDER_ID),
    true,
    Ok(None)
)]
#[case::older_window_row(false, LookupRow::Window(SHORTENED_CLIENT_ORDER_ID), true, Ok(None))]
#[case::older_fill(false, LookupRow::Fill(SHORTENED_CLIENT_ORDER_ID), true, Ok(None))]
#[case::window_row_on_another_instrument(
    false,
    LookupRow::WindowOnAnotherInstrument,
    false,
    Ok(None)
)]
#[case::history_row_of_the_other_side(false, LookupRow::HistoryOfTheOtherSide, false, Ok(None))]
#[case::rows_of_two_venue_orders(
    false,
    LookupRow::TwoHistoryRows,
    false,
    Err("several venue orders")
)]
#[case::rows_of_two_venue_orders_one_withheld(
    false,
    LookupRow::TwoHistoryRowsOneWithheld,
    false,
    Err("several venue orders")
)]
#[case::full_id_row_of_another_venue_order(
    true,
    LookupRow::OnlyAnotherWithTheId,
    false,
    Err("carries its client order ID")
)]
#[case::full_id_row_of_another_venue_order_withheld(
    true,
    LookupRow::WithheldAnotherWithTheId,
    false,
    Err("carries its client order ID")
)]
#[case::full_id_row_withheld_without_venue_order_id(
    false,
    LookupRow::WithheldAnotherWithTheId,
    false,
    Err("does not rule it out")
)]
#[case::full_id_window_row_of_another_venue_order(
    true,
    LookupRow::Window(LONG_CLIENT_ORDER_ID),
    false,
    Err("carries its client order ID")
)]
#[case::full_id_fill_of_another_venue_order(
    true,
    LookupRow::Fill(LONG_CLIENT_ORDER_ID),
    false,
    Err("carries its client order ID")
)]
#[case::window_rows_of_two_venue_orders(
    false,
    LookupRow::TwoWindowRows,
    false,
    Err("several venue orders")
)]
#[case::fills_of_two_venue_orders(
    false,
    LookupRow::FillsOfTwoOrders,
    false,
    Err("carries its client order ID")
)]
#[case::window_row_of_another_cached_order(
    false,
    LookupRow::WindowOfAnotherCachedOrder,
    false,
    Ok(None)
)]
#[case::fill_of_another_cached_order(false, LookupRow::FillOfAnotherCachedOrder, false, Ok(None))]
#[case::history_row_of_a_short_id_order(false, LookupRow::HistoryOfShortIdOrder, false, Ok(None))]
#[case::window_row_of_a_short_id_order(false, LookupRow::WindowOfShortIdOrder, false, Ok(None))]
#[case::fill_of_a_short_id_order(false, LookupRow::FillOfShortIdOrder, false, Ok(None))]
#[case::fill_of_a_short_id_order_adopted_after_the_fill(
    false,
    LookupRow::FillOfAdoptedShortIdOrder,
    false,
    Ok(None)
)]
#[case::own_row_beside_a_short_id_order(
    false,
    LookupRow::HistoryOfShortIdOrderAndTheOrder,
    false,
    Ok(Some("V-OWN-1"))
)]
#[case::history_row_of_a_short_id_order_with_venue_order_id(
    true,
    LookupRow::HistoryOfShortIdOrder,
    false,
    Ok(None)
)]
#[case::window_row_of_a_short_id_order_with_venue_order_id(
    true,
    LookupRow::WindowOfShortIdOrder,
    false,
    Ok(None)
)]
#[case::fill_of_a_short_id_order_with_venue_order_id(
    true,
    LookupRow::FillOfShortIdOrder,
    false,
    Ok(None)
)]
#[case::own_row_indexed_while_the_query_reads(
    false,
    LookupRow::HistoryIndexedForTheOrder,
    false,
    Ok(Some("V-OWN-1"))
)]
#[case::history_row_of_an_unindexed_short_id_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::Fits),
    false,
    Err("the full ID of another cached order")
)]
#[case::window_row_of_an_unindexed_short_id_order(
    false,
    LookupRow::WindowOfUnindexedShortIdOrder,
    false,
    Err("the full ID of another cached order")
)]
#[case::fill_of_an_unindexed_short_id_order(
    false,
    LookupRow::FillOfUnindexedShortIdOrder,
    false,
    Err("carries its client order ID")
)]
#[case::history_row_of_an_unindexed_short_id_order_with_venue_order_id(
    true,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::Fits),
    false,
    Err("carries its client order ID")
)]
#[case::row_placed_before_an_unindexed_short_id_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::CreatedAfterTheRow),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::row_on_the_other_side_of_an_unindexed_short_id_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::OnTheOtherSide),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::row_on_another_instrument_than_an_unindexed_short_id_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::OnAnotherInstrument),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::row_beside_a_short_id_order_holding_another_venue_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::HoldsAnotherVenueOrder),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::row_beside_a_denied_short_id_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::Denied),
    false,
    Ok(Some("V-OTHER-1"))
)]
#[case::row_beside_a_rejected_short_id_order(
    false,
    LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::Rejected),
    false,
    Err("the full ID of another cached order")
)]
#[case::no_row_carries_the_id(false, LookupRow::None, false, Ok(None))]
#[tokio::test]
async fn test_futures_order_lookup_takes_only_the_queried_order(
    #[case] with_venue_order_id: bool,
    #[case] row: LookupRow,
    #[case] created_after_the_rows: bool,
    #[case] expected: Result<Option<&str>, &str>,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new(LONG_CLIENT_ORDER_ID);

    // A day after now, after every row below, or at the epoch, before them
    let created = if created_after_the_rows {
        UnixNanos::from(get_atomic_clock_realtime().get_time_ns().as_u64() + 86_400_000_000_000)
    } else {
        UnixNanos::default()
    };

    let order = add_futures_limit_order_created_at(
        &cache,
        client_order_id,
        test_instrument_id(),
        OrderSide::Buy,
        test_strategy_id(),
        created,
    );

    if with_venue_order_id {
        set_venue_order_id_on_cached_order(&cache, &order, "V-OWN-1");
    } else {
        // A cached order without a venue order ID is in flight when reconciliation queries it
        mark_cached_order_submitted(&cache, &order);
    }

    let history_row = |order_uid: &str, client_id: &str| {
        futures_history_element(
            "OrderCancelled",
            &format!("e-{order_uid}"),
            order_uid,
            "PI_XBTUSD",
            "1000",
            "0",
            1_700_000_000_000,
        )
        .replace(r#""clientId":"""#, &format!(r#""clientId":"{client_id}""#))
    };

    // Newer than `history_row`, with a quantity that does not decode
    let unreadable_row = |order_uid: &str| {
        futures_history_element(
            "OrderCancelled",
            &format!("e-unreadable-{order_uid}"),
            order_uid,
            "PI_XBTUSD",
            "oops",
            "0",
            1_700_000_001_000,
        )
    };

    match row {
        LookupRow::HistoryOfAnother(echoed) => {
            let mut elements = vec![history_row("V-OTHER-1", echoed)];
            if with_venue_order_id {
                elements.push(history_row("V-OWN-1", ""));
            }

            *state.futures_order_history_json.lock().await =
                Some(futures_order_history_json(&elements));
        }
        LookupRow::OnlyAnotherWithTheId => {
            *state.futures_order_history_json.lock().await =
                Some(futures_order_history_json(&[history_row(
                    "V-OTHER-1",
                    LONG_CLIENT_ORDER_ID,
                )]));
        }
        LookupRow::TwoHistoryRows => {
            *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
                history_row("V-OTHER-1", LONG_CLIENT_ORDER_ID),
                history_row("V-OTHER-2", SHORTENED_CLIENT_ORDER_ID),
            ]));
        }
        LookupRow::WithheldAnotherWithTheId => {
            *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
                unreadable_row("V-OTHER-1"),
                history_row("V-OTHER-1", LONG_CLIENT_ORDER_ID),
            ]));
        }
        LookupRow::TwoHistoryRowsOneWithheld => {
            *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
                unreadable_row("V-OTHER-2"),
                history_row("V-OTHER-2", SHORTENED_CLIENT_ORDER_ID),
                history_row("V-OTHER-1", LONG_CLIENT_ORDER_ID),
            ]));
        }
        LookupRow::WindowOnAnotherInstrument => {
            *state.orders_status_response.lock().await = Some(orders_status_body(&[(
                "V-OTHER-1",
                LONG_CLIENT_ORDER_ID,
                "PF_ETHUSD",
                "buy",
                "ENTERED_BOOK",
                0,
            )]));
        }
        LookupRow::HistoryOfTheOtherSide => {
            let row = futures_history_element_sided(
                "OrderCancelled",
                "e-sell",
                "V-OTHER-1",
                "PI_XBTUSD",
                "Sell",
                "1000",
                "0",
                1_700_000_000_000,
            )
            .replace(
                r#""clientId":"""#,
                &format!(r#""clientId":"{LONG_CLIENT_ORDER_ID}""#),
            );
            *state.futures_order_history_json.lock().await =
                Some(futures_order_history_json(&[row]));
        }
        LookupRow::Window(echoed) => {
            *state.orders_status_response.lock().await = Some(orders_status_body(&[(
                "V-OTHER-1",
                echoed,
                "PI_XBTUSD",
                "buy",
                "ENTERED_BOOK",
                0,
            )]));
        }
        LookupRow::Fill(echoed) => {
            *state.fills_response.lock().await =
                Some(recent_fills_body(&[("F-ECHO-1", "V-OTHER-1", echoed)]));
        }
        LookupRow::TwoWindowRows => {
            *state.orders_status_response.lock().await = Some(orders_status_body(&[
                (
                    "V-OTHER-1",
                    LONG_CLIENT_ORDER_ID,
                    "PI_XBTUSD",
                    "buy",
                    "ENTERED_BOOK",
                    0,
                ),
                (
                    "V-OTHER-2",
                    SHORTENED_CLIENT_ORDER_ID,
                    "PI_XBTUSD",
                    "buy",
                    "ENTERED_BOOK",
                    0,
                ),
            ]));
        }
        LookupRow::FillsOfTwoOrders => {
            *state.fills_response.lock().await = Some(recent_fills_body(&[
                ("F-ECHO-1", "V-OTHER-1", LONG_CLIENT_ORDER_ID),
                ("F-ECHO-2", "V-OTHER-2", LONG_CLIENT_ORDER_ID),
            ]));
        }
        LookupRow::WindowOfAnotherCachedOrder | LookupRow::FillOfAnotherCachedOrder => {
            let other = add_limit_order_to_cache(
                &cache,
                ClientOrderId::new(LONG_CLIENT_ORDER_ID_OTHER_DAY),
            );
            set_venue_order_id_on_cached_order(&cache, &other, "V-OTHER-1");

            if matches!(row, LookupRow::WindowOfAnotherCachedOrder) {
                *state.orders_status_response.lock().await = Some(orders_status_body(&[(
                    "V-OTHER-1",
                    SHORTENED_CLIENT_ORDER_ID,
                    "PI_XBTUSD",
                    "buy",
                    "ENTERED_BOOK",
                    0,
                )]));
            } else {
                *state.fills_response.lock().await = Some(recent_fills_body(&[(
                    "F-OTHER-1",
                    "V-OTHER-1",
                    SHORTENED_CLIENT_ORDER_ID,
                )]));
            }
        }
        LookupRow::HistoryOfShortIdOrder
        | LookupRow::HistoryOfShortIdOrderAndTheOrder
        | LookupRow::WindowOfShortIdOrder
        | LookupRow::FillOfShortIdOrder
        | LookupRow::FillOfAdoptedShortIdOrder => {
            // An order adopted from a venue report is created after the venue placed and filled it
            let created = if matches!(row, LookupRow::FillOfAdoptedShortIdOrder) {
                UnixNanos::from(
                    get_atomic_clock_realtime().get_time_ns().as_u64() + 86_400_000_000_000,
                )
            } else {
                UnixNanos::default()
            };

            let other = add_futures_limit_order_created_at(
                &cache,
                ClientOrderId::new(SHORTENED_CLIENT_ORDER_ID),
                test_instrument_id(),
                OrderSide::Buy,
                test_strategy_id(),
                created,
            );
            set_venue_order_id_on_cached_order(&cache, &other, "V-OTHER-1");

            match row {
                LookupRow::WindowOfShortIdOrder => {
                    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
                        "V-OTHER-1",
                        SHORTENED_CLIENT_ORDER_ID,
                        "PI_XBTUSD",
                        "buy",
                        "ENTERED_BOOK",
                        0,
                    )]));
                }
                LookupRow::FillOfShortIdOrder | LookupRow::FillOfAdoptedShortIdOrder => {
                    *state.fills_response.lock().await = Some(recent_fills_body(&[(
                        "F-OTHER-1",
                        "V-OTHER-1",
                        SHORTENED_CLIENT_ORDER_ID,
                    )]));
                }
                _ => {
                    let mut elements = vec![history_row("V-OTHER-1", SHORTENED_CLIENT_ORDER_ID)];
                    if matches!(row, LookupRow::HistoryOfShortIdOrderAndTheOrder) {
                        elements.push(history_row("V-OWN-1", LONG_CLIENT_ORDER_ID));
                    }

                    *state.futures_order_history_json.lock().await =
                        Some(futures_order_history_json(&elements));
                }
            }
        }
        LookupRow::HistoryOfUnindexedShortIdOrder(_)
        | LookupRow::WindowOfUnindexedShortIdOrder
        | LookupRow::FillOfUnindexedShortIdOrder => {
            let (instrument_id, side, created) = match row {
                LookupRow::HistoryOfUnindexedShortIdOrder(
                    UnindexedShortIdOrder::CreatedAfterTheRow,
                ) => (
                    test_instrument_id(),
                    OrderSide::Buy,
                    UnixNanos::from(
                        get_atomic_clock_realtime().get_time_ns().as_u64() + 86_400_000_000_000,
                    ),
                ),
                LookupRow::HistoryOfUnindexedShortIdOrder(
                    UnindexedShortIdOrder::OnTheOtherSide,
                ) => (test_instrument_id(), OrderSide::Sell, UnixNanos::default()),
                LookupRow::HistoryOfUnindexedShortIdOrder(
                    UnindexedShortIdOrder::OnAnotherInstrument,
                ) => (
                    InstrumentId::from("PF_ETHUSD.KRAKEN"),
                    OrderSide::Buy,
                    UnixNanos::default(),
                ),
                _ => (test_instrument_id(), OrderSide::Buy, UnixNanos::default()),
            };

            let other = add_futures_limit_order_created_at(
                &cache,
                ClientOrderId::new(SHORTENED_CLIENT_ORDER_ID),
                instrument_id,
                side,
                test_strategy_id(),
                created,
            );

            match row {
                LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::Denied) => {
                    deny_cached_order(&cache, &other);
                }
                LookupRow::HistoryOfUnindexedShortIdOrder(
                    UnindexedShortIdOrder::HoldsAnotherVenueOrder,
                ) => {
                    mark_cached_order_submitted(&cache, &other);
                    set_venue_order_id_on_cached_order(&cache, &other, "V-OTHER-2");
                }
                LookupRow::HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder::Rejected) => {
                    mark_cached_order_rejected(&cache, &other);
                }
                _ => mark_cached_order_submitted(&cache, &other),
            }

            match row {
                LookupRow::WindowOfUnindexedShortIdOrder => {
                    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
                        "V-OTHER-1",
                        SHORTENED_CLIENT_ORDER_ID,
                        "PI_XBTUSD",
                        "buy",
                        "ENTERED_BOOK",
                        0,
                    )]));
                }
                LookupRow::FillOfUnindexedShortIdOrder => {
                    *state.fills_response.lock().await = Some(recent_fills_body(&[(
                        "F-OTHER-1",
                        "V-OTHER-1",
                        SHORTENED_CLIENT_ORDER_ID,
                    )]));
                }
                _ => {
                    *state.futures_order_history_json.lock().await =
                        Some(futures_order_history_json(&[history_row(
                            "V-OTHER-1",
                            SHORTENED_CLIENT_ORDER_ID,
                        )]));
                }
            }
        }
        LookupRow::HistoryIndexedForTheOrder => {
            cache
                .borrow_mut()
                .add_venue_order_id(&client_order_id, &VenueOrderId::from("V-OWN-1"), false)
                .unwrap();
            *state.futures_order_history_json.lock().await =
                Some(futures_order_history_json(&[history_row(
                    "V-OWN-1",
                    LONG_CLIENT_ORDER_ID,
                )]));
        }
        LookupRow::None => {}
    }

    // As the engine's targeted query does, the command carries the order's venue order ID
    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        with_venue_order_id.then(|| VenueOrderId::from("V-OWN-1")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    assert_lookup_result(expected, result, client_order_id);

    if let LookupRow::Window(_) = row {
        let body = state
            .orders_status_request_body
            .lock()
            .await
            .clone()
            .expect("orders-status request recorded");
        // The window is asked about the order under both forms the venue can hold it under
        assert!(
            body.contains(&format!("cliOrdIds={LONG_CLIENT_ORDER_ID}"))
                && body.contains(&format!("cliOrdIds={SHORTENED_CLIENT_ORDER_ID}")),
            "{body}"
        );
    }
}

/// Without a cached order to check a row's instrument, side and placement against, the echo alone
/// ties a row to the queried order unless the cache indexes the row's venue order for another
/// order or, indexing it for none, another cached order sent without a venue order ID holds the
/// echo as its full ID and fits the row by its instrument, side and creation, and with the venue
/// order ID known a row of another venue order that can be the order leaves the answer open, so the
/// query fails and reconciliation defers.
#[rstest]
#[case::echoing_row(
    false,
    Some(LONG_CLIENT_ORDER_ID),
    ShortIdOrder::Absent,
    Ok(Some("V-OTHER-1"))
)]
#[case::shortened_echoing_row(
    false,
    Some(SHORTENED_CLIENT_ORDER_ID),
    ShortIdOrder::Absent,
    Ok(Some("V-OTHER-1"))
)]
#[case::echoing_row_of_another_venue_order(
    true,
    Some(LONG_CLIENT_ORDER_ID),
    ShortIdOrder::Absent,
    Err("carries its client order ID")
)]
#[case::no_row(true, None, ShortIdOrder::Absent, Ok(None))]
#[case::row_of_a_short_id_order(
    false,
    Some(SHORTENED_CLIENT_ORDER_ID),
    ShortIdOrder::Indexed,
    Ok(None)
)]
#[case::row_of_a_short_id_order_with_venue_order_id(
    true,
    Some(SHORTENED_CLIENT_ORDER_ID),
    ShortIdOrder::Indexed,
    Ok(None)
)]
#[case::row_of_an_unindexed_short_id_order(
    false,
    Some(SHORTENED_CLIENT_ORDER_ID),
    ShortIdOrder::Unindexed,
    Err("the full ID of another cached order")
)]
#[tokio::test]
async fn test_futures_order_lookup_without_a_cached_order_takes_the_echo(
    #[case] with_venue_order_id: bool,
    #[case] echoed: Option<&str>,
    #[case] short_id_order: ShortIdOrder,
    #[case] expected: Result<Option<&str>, &str>,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new(LONG_CLIENT_ORDER_ID);

    if !matches!(short_id_order, ShortIdOrder::Absent) {
        let other = add_limit_order_to_cache(&cache, ClientOrderId::new(SHORTENED_CLIENT_ORDER_ID));
        if matches!(short_id_order, ShortIdOrder::Indexed) {
            set_venue_order_id_on_cached_order(&cache, &other, "V-OTHER-1");
        } else {
            mark_cached_order_submitted(&cache, &other);
        }
    }

    if let Some(echoed) = echoed {
        let row = futures_history_element(
            "OrderCancelled",
            "e-other",
            "V-OTHER-1",
            "PI_XBTUSD",
            "1000",
            "0",
            1_700_000_000_000,
        )
        .replace(r#""clientId":"""#, &format!(r#""clientId":"{echoed}""#));
        *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[row]));
    }

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        with_venue_order_id.then(|| VenueOrderId::from("V-OWN-1")),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    assert_lookup_result(expected, result, client_order_id);
}

/// Asserts a lookup's result: the venue order ID of the report it takes, named by the queried
/// client order ID, no report, or an error whose message holds the expected text.
fn assert_lookup_result(
    expected: Result<Option<&str>, &str>,
    result: anyhow::Result<Option<OrderStatusReport>>,
    client_order_id: ClientOrderId,
) {
    match (expected, result) {
        (Ok(None), Ok(None)) => {}
        (Ok(Some(venue_order_id)), Ok(Some(report))) => {
            assert_eq!(report.venue_order_id, VenueOrderId::from(venue_order_id));
            assert_eq!(report.client_order_id, Some(client_order_id));
        }
        (Err(message), Err(e)) => {
            assert!(
                format!("{e:#}").contains(message),
                "unexpected error: {e:#}"
            );
        }
        (expected, result) => panic!("expected {expected:?}, received {result:?}"),
    }
}

/// A recent `/fills` body with one fill per `(fill_id, order_id, cli_ord_id)` of one contract.
fn recent_fills_body(fills: &[(&str, &str, &str)]) -> String {
    let fill_time = jiff::Timestamp::now().to_string();

    let rows: Vec<String> = fills
        .iter()
        .map(|(fill_id, order_id, echoed)| {
            format!(
                r#"{{"fill_id":"{fill_id}","symbol":"PI_XBTUSD","side":"buy","order_id":"{order_id}","cli_ord_id":"{echoed}","fillTime":"{fill_time}","size":1,"price":50000.0,"fillType":"taker","fee_paid":0.0,"fee_currency":"USD"}}"#
            )
        })
        .collect();

    format!(r#"{{"result":"success","fills":[{}]}}"#, rows.join(","))
}

/// Where a row carrying the queried client order ID appears in a lookup test.
#[derive(Clone, Copy, Debug)]
enum LookupRow {
    /// A history row of `V-OTHER-1` echoing this ID, beside the order's own row when it has a
    /// venue order ID.
    HistoryOfAnother(&'static str),
    /// Only a history row of `V-OTHER-1` echoing the full ID, the order's own row absent.
    OnlyAnotherWithTheId,
    /// As `OnlyAnotherWithTheId`, with an unreadable newer row withholding `V-OTHER-1`.
    WithheldAnotherWithTheId,
    /// As `TwoHistoryRows`, with an unreadable newer row withholding `V-OTHER-2`.
    TwoHistoryRowsOneWithheld,
    /// History rows of `V-OTHER-1` and `V-OTHER-2`, echoing the full and the shortened ID.
    TwoHistoryRows,
    /// A window entry of `V-OTHER-1` echoing the full ID on another instrument.
    WindowOnAnotherInstrument,
    /// A history row of `V-OTHER-1` echoing the full ID on the other side.
    HistoryOfTheOtherSide,
    /// A window entry of `V-OTHER-1` echoing this ID.
    Window(&'static str),
    /// A recent fill of `V-OTHER-1` echoing this ID.
    Fill(&'static str),
    /// Window entries of `V-OTHER-1` and `V-OTHER-2`, echoing the full and the shortened ID.
    TwoWindowRows,
    /// Recent fills of `V-OTHER-1` and `V-OTHER-2`, each echoing the full ID.
    FillsOfTwoOrders,
    /// A window entry echoing the shortened ID of `V-OTHER-1`, which the cache indexes for another
    /// order whose ID shortens alike.
    WindowOfAnotherCachedOrder,
    /// A recent fill echoing the shortened ID of `V-OTHER-1`, which the cache indexes for another
    /// order whose ID shortens alike.
    FillOfAnotherCachedOrder,
    /// A history row of `V-OTHER-1` echoing the shortened ID, which the cache indexes for another
    /// order holding that form as its full ID.
    HistoryOfShortIdOrder,
    /// As `HistoryOfShortIdOrder`, beside a history row of `V-OWN-1` echoing the full ID.
    HistoryOfShortIdOrderAndTheOrder,
    /// A window entry of `V-OTHER-1` echoing the shortened ID, which the cache indexes for another
    /// order holding that form as its full ID.
    WindowOfShortIdOrder,
    /// A recent fill of `V-OTHER-1` echoing the shortened ID, which the cache indexes for another
    /// order holding that form as its full ID.
    FillOfShortIdOrder,
    /// As `FillOfShortIdOrder`, with the other order created a day after the fill.
    FillOfAdoptedShortIdOrder,
    /// A history row of `V-OWN-1` echoing the full ID, which the cache indexes for the order while
    /// the order carries no venue order ID, as when it is accepted while the query reads.
    HistoryIndexedForTheOrder,
    /// A history row of `V-OTHER-1`, which the cache indexes for no order, echoing the shortened ID
    /// another cached order holds as its full ID.
    HistoryOfUnindexedShortIdOrder(UnindexedShortIdOrder),
    /// A window entry of `V-OTHER-1`, as `HistoryOfUnindexedShortIdOrder` with an order that fits.
    WindowOfUnindexedShortIdOrder,
    /// A recent fill of `V-OTHER-1`, as `HistoryOfUnindexedShortIdOrder` with an order that fits.
    FillOfUnindexedShortIdOrder,
    /// No row carries the ID.
    None,
}

/// The state of the cached order holding the shortened ID as its full ID, beside an unindexed row
/// echoing it. Unless stated, it is submitted without a venue order ID, on the row's instrument and
/// side, and created before the row's placement, as while its acknowledgement is in flight.
#[derive(Clone, Copy, Debug)]
enum UnindexedShortIdOrder {
    /// Fits the row.
    Fits,
    /// Created a day after the test starts, long after the row's placement.
    CreatedAfterTheRow,
    /// On the other side.
    OnTheOtherSide,
    /// On another instrument.
    OnAnotherInstrument,
    /// Submitted and accepted as `V-OTHER-2`.
    HoldsAnotherVenueOrder,
    /// Denied, so never sent.
    Denied,
    /// Submitted and rejected, so closed without a venue order ID.
    Rejected,
}

/// The cached order, if any, holding the shortened ID as its full ID in an uncached lookup.
#[derive(Clone, Copy, Debug)]
enum ShortIdOrder {
    /// No such order is cached.
    Absent,
    /// Submitted, with no venue order ID.
    Unindexed,
    /// Cached, with `V-OTHER-1` indexed for it.
    Indexed,
}

/// The open-orders read lists the held order's 1,000 contracts as last updated then; a window copy
/// lists 5.
const OPEN_ORDER_UPDATED: &str = "2023-04-07T14:15:30.250Z";

/// A window copy of an order the open-orders read already returned names that report by the cached
/// order the window attributed it to and is dropped, so the order reaches reconciliation once with
/// the open-orders fields. A copy updated later lends the report its state and its rules: a fully
/// executed one is withheld, leaving mass status incomplete, and a canceled one with executions
/// passes; an older copy lends nothing more. A copy the window cannot attribute is withheld,
/// leaving the report unnamed and mass status incomplete.
#[rstest]
#[case::later_update(
    &[("V-HELD-030", "ENTERED_BOOK", 0)],
    "2026-09-12T04:05:06.300Z",
    Some((OrderStatus::Accepted, "5", Some(LONG_CLIENT_ORDER_ID))),
    true
)]
#[case::older_update(
    &[("V-HELD-030", "ENTERED_BOOK", 0)],
    "2023-04-07T14:15:30.000Z",
    Some((OrderStatus::Accepted, "1000", Some(LONG_CLIENT_ORDER_ID))),
    true
)]
#[case::later_cancel(
    &[("V-HELD-030", "CANCELLED", 0)],
    OPEN_ORDER_UPDATED,
    Some((OrderStatus::Canceled, "5", Some(LONG_CLIENT_ORDER_ID))),
    true
)]
#[case::later_cancel_with_executions(
    &[("V-HELD-030", "CANCELLED", 2)],
    OPEN_ORDER_UPDATED,
    Some((OrderStatus::Canceled, "5", Some(LONG_CLIENT_ORDER_ID))),
    true
)]
#[case::fully_executed(&[("V-HELD-030", "FULLY_EXECUTED", 5)], OPEN_ORDER_UPDATED, None, false)]
#[case::ambiguous_copy(
    &[("V-HELD-030", "ENTERED_BOOK", 0), ("V-HELD-031", "ENTERED_BOOK", 0)],
    "2026-09-12T04:05:06.300Z",
    Some((OrderStatus::Accepted, "1000", None)),
    false
)]
#[tokio::test]
async fn test_futures_window_copy_of_a_venue_read_order_names_it_once(
    #[case] window: &[(&str, &str, u32)],
    #[case] window_updated: &str,
    #[case] expected: Option<(OrderStatus, &str, Option<&str>)>,
    #[case] complete: bool,
    #[values(false, true)] mass_status: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let held = add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID));
    mark_cached_order_pending_cancel_while_held(&cache, &held);
    // The venue rests the held order, whose acknowledgement the node missed
    *state.futures_open_orders_json.lock().await =
        Some(futures_open_orders_json("V-HELD-030", "PI_XBTUSD"));

    let entries: Vec<(&str, &str, &str, &str, &str, u32)> = window
        .iter()
        .map(|(venue_order_id, status, filled)| {
            (
                *venue_order_id,
                LONG_CLIENT_ORDER_ID,
                "PI_XBTUSD",
                "buy",
                *status,
                *filled,
            )
        })
        .collect();

    *state.orders_status_response.lock().await =
        Some(orders_status_body_updated_at(&entries, window_updated));

    let reports: Vec<OrderStatusReport> = if mass_status {
        let mass_status = client
            .generate_mass_status(None)
            .await
            .unwrap()
            .expect("mass status available");
        assert_eq!(mass_status.reports_complete(), complete);
        mass_status.order_reports().values().cloned().collect()
    } else {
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

        client.generate_order_status_reports(&cmd).await.unwrap()
    };

    let held_reports: Vec<(OrderStatus, Quantity, Option<ClientOrderId>)> = reports
        .iter()
        .filter(|report| report.venue_order_id == VenueOrderId::from("V-HELD-030"))
        .map(|report| (report.order_status, report.quantity, report.client_order_id))
        .collect();

    let expected: Vec<(OrderStatus, Quantity, Option<ClientOrderId>)> = expected
        .map(|(status, quantity, named)| {
            (
                status,
                Quantity::from(quantity),
                named.map(ClientOrderId::from),
            )
        })
        .into_iter()
        .collect();

    assert_eq!(held_reports, expected);
}

/// A closed history report keeps its state however the window copy reads, so a later fully
/// executed copy of an order the history already closed neither displaces the report nor leaves
/// mass status incomplete.
#[rstest]
#[tokio::test]
async fn test_futures_window_copy_leaves_a_closed_history_report_alone() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let held = add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID));
    mark_cached_order_pending_cancel_while_held(&cache, &held);
    *state.futures_order_history_json.lock().await =
        Some(futures_order_history_json(&[futures_history_element(
            "OrderCancelled",
            "e-closed",
            "V-HELD-030",
            "PI_XBTUSD",
            "1000",
            "0",
            1_680_876_930_250,
        )]));
    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
        "V-HELD-030",
        LONG_CLIENT_ORDER_ID,
        "PI_XBTUSD",
        "buy",
        "FULLY_EXECUTED",
        5,
    )]));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    assert!(mass_status.reports_complete());
    let report = mass_status
        .order_reports()
        .get(&VenueOrderId::from("V-HELD-030"))
        .cloned()
        .expect("the history report stands");
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from(LONG_CLIENT_ORDER_ID))
    );
}

/// A report path of the futures client, for the naming test below.
#[derive(Clone, Copy, Debug)]
enum ReportPath {
    BulkHistory,
    MassStatusOrders,
    MassStatusFills,
    FillReports,
    Lookup,
    QueryOrder,
}

/// An order sent with a shortened client order ID is echoed in that form, so every report of an
/// order the cache indexes by venue order ID takes the cached client order ID, while a report of an
/// order the cache does not hold keeps the echo.
#[rstest]
#[case::bulk_history(ReportPath::BulkHistory)]
#[case::mass_status_orders(ReportPath::MassStatusOrders)]
#[case::mass_status_fills(ReportPath::MassStatusFills)]
#[case::fill_reports(ReportPath::FillReports)]
#[case::lookup(ReportPath::Lookup)]
#[case::query_order(ReportPath::QueryOrder)]
#[tokio::test]
async fn test_futures_reports_of_a_cached_order_carry_its_client_order_id(
    #[case] path: ReportPath,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new(LONG_CLIENT_ORDER_ID);
    let order = add_limit_order_to_cache(&cache, client_order_id);
    set_venue_order_id_on_cached_order(&cache, &order, "V-LEGACY-1");

    let history_row = |order_uid: &str| {
        futures_history_element(
            "OrderCancelled",
            &format!("e-{order_uid}"),
            order_uid,
            "PI_XBTUSD",
            "1000",
            "0",
            1_700_000_000_000,
        )
        .replace(
            r#""clientId":"""#,
            &format!(r#""clientId":"{SHORTENED_CLIENT_ORDER_ID}""#),
        )
    };

    *state.futures_order_history_json.lock().await = Some(futures_order_history_json(&[
        history_row("V-LEGACY-1"),
        history_row("V-UNKNOWN-1"),
    ]));

    let fill = |fill_id: &str, order_id: &str| {
        format!(
            r#"{{"fill_id":"{fill_id}","symbol":"PI_XBTUSD","side":"buy","order_id":"{order_id}","cli_ord_id":"{SHORTENED_CLIENT_ORDER_ID}","fillTime":"2023-04-07T15:20:45.500Z","size":1,"price":50000.0,"fillType":"taker","fee_paid":0.0,"fee_currency":"USD"}}"#
        )
    };

    *state.fills_response.lock().await = Some(format!(
        r#"{{"result":"success","fills":[{},{}]}}"#,
        fill("F-LEGACY-1", "V-LEGACY-1"),
        fill("F-UNKNOWN-1", "V-UNKNOWN-1"),
    ));

    let named: Vec<(VenueOrderId, Option<ClientOrderId>)> = match path {
        ReportPath::BulkHistory => client
            .generate_order_status_reports(&history_orders_cmd())
            .await
            .unwrap()
            .into_iter()
            .map(|report| (report.venue_order_id, report.client_order_id))
            .collect(),
        ReportPath::MassStatusOrders => client
            .generate_mass_status(None)
            .await
            .unwrap()
            .expect("mass status available")
            .order_reports()
            .values()
            .map(|report| (report.venue_order_id, report.client_order_id))
            .collect(),
        ReportPath::MassStatusFills => client
            .generate_mass_status(None)
            .await
            .unwrap()
            .expect("mass status available")
            .fill_reports()
            .values()
            .flatten()
            .map(|fill| (fill.venue_order_id, fill.client_order_id))
            .collect(),
        ReportPath::FillReports => client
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
            .unwrap()
            .into_iter()
            .map(|fill| (fill.venue_order_id, fill.client_order_id))
            .collect(),
        ReportPath::Lookup => {
            let cmd = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(test_instrument_id()),
                Some(client_order_id),
                Some(VenueOrderId::from("V-LEGACY-1")),
                None,
                None,
                None,
            );

            let report = client
                .generate_order_status_report(&cmd)
                .await
                .unwrap()
                .expect("the order is reported");
            vec![(report.venue_order_id, report.client_order_id)]
        }
        ReportPath::QueryOrder => {
            *state.futures_open_orders_json.lock().await =
                Some(futures_open_orders_json("V-LEGACY-1", "PI_XBTUSD"));
            client
                .query_order(QueryOrder::new(
                    test_trader_id(),
                    None,
                    test_strategy_id(),
                    test_instrument_id(),
                    client_order_id,
                    Some(VenueOrderId::from("V-LEGACY-1")),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            let event =
                recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

            let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
                panic!("expected an order status report, received {event:?}");
            };

            vec![(report.venue_order_id, report.client_order_id)]
        }
    };

    let name_of = |venue_order_id: &str| {
        named
            .iter()
            .filter(|(id, _)| *id == VenueOrderId::from(venue_order_id))
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
    };

    assert!(
        name_of("V-LEGACY-1")
            .iter()
            .all(|name| *name == Some(client_order_id)),
        "{named:?}"
    );
    assert!(!name_of("V-LEGACY-1").is_empty(), "{named:?}");

    // Mass status withholds the uncached control on its own rules, so the bulk paths carry it
    if matches!(path, ReportPath::BulkHistory | ReportPath::FillReports) {
        assert_eq!(
            name_of("V-UNKNOWN-1"),
            vec![Some(ClientOrderId::from(SHORTENED_CLIENT_ORDER_ID))],
            "an order the cache does not hold keeps the echo"
        );
    }
}

/// The client order ID request returns every order holding the ID, so a window report of another
/// instrument, here an order whose ID shortens alike, stays out of a run scoped to one instrument
/// and is kept in an unscoped one.
#[rstest]
#[case::scoped_to_the_held_order(Some("PI_XBTUSD.KRAKEN"), false)]
#[case::unscoped(None, true)]
#[tokio::test]
async fn test_futures_scoped_window_run_keeps_only_its_instrument(
    #[case] instrument_id: Option<&str>,
    #[case] reported: bool,
) {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let held = add_limit_order_to_cache(&cache, ClientOrderId::new(LONG_CLIENT_ORDER_ID));
    mark_cached_order_pending_cancel_while_held(&cache, &held);
    let other = add_futures_limit_order_to_cache(
        &cache,
        ClientOrderId::new(LONG_CLIENT_ORDER_ID_OTHER_DAY),
        InstrumentId::from("PF_ETHUSD.KRAKEN"),
        OrderSide::Buy,
        test_strategy_id(),
    );
    set_venue_order_id_on_cached_order(&cache, &other, "V-ETH-1");
    *state.orders_status_response.lock().await = Some(orders_status_body(&[(
        "V-ETH-1",
        SHORTENED_CLIENT_ORDER_ID,
        "PF_ETHUSD",
        "buy",
        "ENTERED_BOOK",
        0,
    )]));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert_eq!(
        reports
            .iter()
            .any(|report| report.venue_order_id == VenueOrderId::from("V-ETH-1")),
        reported,
        "{reports:?}"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_orders_status_failure_fails_report_generation() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-005"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-005");
    *state.orders_status_response.lock().await =
        Some(r#"{"result":"error","error":"maintenance"}"#.to_string());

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

    let result = client.generate_order_status_reports(&cmd).await;

    let error = result.expect_err("orders-status failure must propagate");
    assert!(
        error.to_string().contains("maintenance"),
        "unexpected error: {error}"
    );
}

const ORDERS_STATUS_FULLY_EXECUTED: &str = r#"{
    "result": "success",
    "orders": [
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-006",
                "cliOrdId": "futures-filled-006",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 1,
                "filled": 1,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.200Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "FULLY_EXECUTED",
            "updateReason": "FULL_FILL",
            "error": null
        }
    ]
}"#;

fn fills_fully_executed_now() -> String {
    let fill_time = jiff::Timestamp::now() - jiff::Span::new().seconds(1);
    format!(
        r#"{{"result":"success","fills":[{{"fill_id":"f-006-1","symbol":"PI_XBTUSD","side":"buy","order_id":"V-HELD-006","fillTime":"{fill_time}","size":1,"price":50000.5,"fillType":"taker","cli_ord_id":"futures-filled-006","fee_paid":0.0,"fee_currency":"USD"}}]}}"#
    )
}

#[rstest]
#[tokio::test]
async fn test_futures_targeted_fully_executed_prefers_fill_pricing() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    add_limit_order_to_cache(&cache, ClientOrderId::new("futures-filled-006"));
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_FULLY_EXECUTED.to_string());
    *state.fills_response.lock().await = Some(fills_fully_executed_now());

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        Some(ClientOrderId::new("futures-filled-006")),
        None,
        None,
        None,
        None,
    );

    let report = client.generate_order_status_report(&cmd).await.unwrap();

    let report = report.expect("fully executed order resolved");
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(
        report.avg_px,
        Some(rust_decimal::Decimal::from_str_exact("50000.5").unwrap()),
        "the fills-derived report must price the execution, was {:?}",
        report.avg_px
    );
}

const ORDERS_STATUS_OPEN_AND_FILLED: &str = r#"{
    "result": "success",
    "orders": [
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-007",
                "cliOrdId": "futures-held-007",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 1,
                "filled": 0,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.100Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "ENTERED_BOOK",
            "updateReason": null,
            "error": null
        },
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-008",
                "cliOrdId": "futures-filled-008",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": 1,
                "filled": 1,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.200Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "FULLY_EXECUTED",
            "updateReason": "FULL_FILL",
            "error": null
        }
    ]
}"#;

const ORDERS_STATUS_UNPARSABLE_QUANTITY: &str = r#"{
    "result": "success",
    "orders": [
        {
            "order": {
                "type": "ORDER",
                "orderId": "V-HELD-009",
                "cliOrdId": "futures-held-009",
                "symbol": "PI_XBTUSD",
                "side": "buy",
                "quantity": null,
                "filled": 0,
                "limitPrice": 50000.0,
                "reduceOnly": false,
                "timestamp": "2026-09-12T04:05:06.100Z",
                "lastUpdateTimestamp": "2026-09-12T04:05:06.100Z",
                "algoId": null,
                "priceTriggerOptions": null,
                "triggerTime": null
            },
            "status": "ENTERED_BOOK",
            "updateReason": null,
            "error": null
        }
    ]
}"#;

#[rstest]
#[tokio::test]
async fn test_futures_open_order_reports_exclude_unpriced_filled() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let open_order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-007"));
    set_venue_order_id_on_cached_order(&cache, &open_order, "V-HELD-007");
    let filled_order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-filled-008"));
    set_venue_order_id_on_cached_order(&cache, &filled_order, "V-HELD-008");
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_OPEN_AND_FILLED.to_string());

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

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert!(
        reports
            .iter()
            .any(|report| report.venue_order_id == VenueOrderId::from("V-HELD-007")),
        "open order reported from the orders-status window, was {reports:?}"
    );
    assert!(
        reports
            .iter()
            .all(|report| report.venue_order_id != VenueOrderId::from("V-HELD-008")),
        "fully executed entry must defer to the fills-paired targeted path"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_targeted_fully_executed_without_fills_defers() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    add_limit_order_to_cache(&cache, ClientOrderId::new("futures-filled-006"));
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_FULLY_EXECUTED.to_string());

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        Some(ClientOrderId::new("futures-filled-006")),
        None,
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    let error = result.expect_err("unpriced fully executed order must defer");
    assert!(
        error.to_string().contains("without visible fills"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_orders_status_parse_failure_fails_lookup() {
    // Ok(None) would let recon close an order that is live at the venue
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    add_limit_order_to_cache(&cache, ClientOrderId::new("futures-held-009"));
    *state.orders_status_response.lock().await =
        Some(ORDERS_STATUS_UNPARSABLE_QUANTITY.to_string());

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        Some(ClientOrderId::new("futures-held-009")),
        None,
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    let error = result.expect_err("unparsable entry must fail the lookup");
    assert!(
        error
            .to_string()
            .contains("rather than the order as absent"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_targeted_absent_order_returns_none() {
    let (client, _rx, cache, _state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    add_limit_order_to_cache(&cache, ClientOrderId::new("futures-absent-010"));

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
        Some(ClientOrderId::new("futures-absent-010")),
        None,
        None,
        None,
        None,
    );

    let report = client.generate_order_status_report(&cmd).await.unwrap();

    assert_eq!(report, None, "venue absence must surface as Ok(None)");
}

#[rstest]
#[tokio::test]
async fn test_futures_mass_status_excludes_unpriced_filled() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-filled-006"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-HELD-006");
    *state.orders_status_response.lock().await = Some(ORDERS_STATUS_FULLY_EXECUTED.to_string());

    let mass_status = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status available");

    assert!(
        !mass_status
            .order_reports()
            .contains_key(&VenueOrderId::from("V-HELD-006")),
        "fully executed entry must defer to fills-paired pricing"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_ambiguous_modify_failure_does_not_emit_modify_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            modify: OrderCommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("spot-modify-ambiguous-001");
    let order = add_spot_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(&order, VenueOrderId::from("S-MODIFY")))
        .unwrap();
    wait_for_count(&state.modify_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_futures_structured_modify_rejection_emits_modify_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            modify: OrderCommandResponse::StructuredReject,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-modify-rejected-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(&order, VenueOrderId::from("F-MODIFY")))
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
            assert!(event.reason.contains("notFound"));
        }
        other => panic!("Expected ModifyRejected event, was {other:?}"),
    }

    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_futures_ambiguous_modify_failure_does_not_emit_modify_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            modify: OrderCommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-modify-ambiguous-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(&order, VenueOrderId::from("F-MODIFY")))
        .unwrap();
    wait_for_count(&state.modify_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_futures_unknown_modify_status_does_not_emit_modify_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            modify: OrderCommandResponse::UnknownStatus,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-modify-unknown-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(&order, VenueOrderId::from("F-MODIFY")))
        .unwrap();
    wait_for_count(&state.modify_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 1);
}

/// A documented edit refusal, by edit status or by error code, emits `OrderModifyRejected` with the
/// venue's status or code as its reason and the modify command as its causation.
#[rstest]
#[case::invalid_price(
    r#"{"result":"success","editStatus":{"status":"invalidPrice","orderId":"F-MODIFY","orderEvents":[]}}"#,
    "invalidPrice"
)]
#[case::order_for_edit_not_found(
    r#"{"result":"success","editStatus":{"status":"orderForEditNotFound","orderEvents":[]}}"#,
    "orderForEditNotFound"
)]
#[case::edit_already_held(
    r#"{"result":"success","editStatus":{"status":"editAlreadyHeld","orderId":"F-MODIFY","orderEvents":[]}}"#,
    "editAlreadyHeld"
)]
#[case::market_is_cancel_only(
    r#"{"result":"success","editStatus":{"status":"marketIsCancelOnly","orderId":"F-MODIFY","orderEvents":[]}}"#,
    "marketIsCancelOnly"
)]
#[case::cancel_only(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"cancelOnly"}"#,
    "cancelOnly"
)]
#[case::invalid_argument(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"invalidArgument"}"#,
    "invalidArgument"
)]
#[case::authentication_error(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"authenticationError"}"#,
    "authenticationError"
)]
#[case::nonce_below_threshold(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"nonceBelowThreshold"}"#,
    "nonceBelowThreshold"
)]
#[case::nonce_duplicate(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"nonceDuplicate"}"#,
    "nonceDuplicate"
)]
#[tokio::test]
async fn test_futures_refused_edit_emits_modify_rejected(
    #[case] body: &'static str,
    #[case] reason: &str,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            modify: OrderCommandResponse::Body(body),
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-modify-refused-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    let command = modify_order_command(&order, VenueOrderId::from("F-MODIFY"));
    let command_id = command.command_id;

    client.modify_order(command).unwrap();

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
            assert_eq!(
                event.reason.as_str(),
                format!("modify-order error: {reason}"),
                "{event:?}"
            );
            assert_eq!(event.causation_id, Some(command_id));
        }
        other => panic!("Expected ModifyRejected event, was {other:?}"),
    }

    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 1);
}

/// An edit response that does not establish whether the venue applied the edit emits neither
/// `OrderModifyRejected` nor `OrderModifyDenied`, so an order the venue removed is not restored.
#[rstest]
#[case::ioc_would_not_execute(
    r#"{"result":"success","editStatus":{"status":"iocWouldNotExecute","orderId":"F-MODIFY","orderEvents":[]}}"#
)]
#[case::self_fill(
    r#"{"result":"success","editStatus":{"status":"selfFill","orderId":"F-MODIFY","orderEvents":[]}}"#
)]
#[case::post_would_execute(
    r#"{"result":"success","editStatus":{"status":"postWouldExecute","orderId":"F-MODIFY","orderEvents":[]}}"#
)]
#[case::rate_limited(
    r#"{"result":"error","serverTime":"2020-08-27T17:03:33.196Z","error":"apiLimitExceeded"}"#
)]
#[tokio::test]
async fn test_futures_unsettled_edit_does_not_emit_modify_rejected(#[case] body: &'static str) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            modify: OrderCommandResponse::Body(body),
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("futures-modify-unsettled-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(&order, VenueOrderId::from("F-MODIFY")))
        .unwrap();
    wait_for_count(&state.modify_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| match event {
        OrderEventAny::ModifyRejected(event) => event.client_order_id == client_order_id,
        OrderEventAny::ModifyDenied(event) => event.client_order_id == client_order_id,
        _ => false,
    })
    .await;

    assert_eq!(state.modify_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_spot_whole_batch_submit_failure_does_not_reject_children() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    let first_id = ClientOrderId::new("spot-batch-ambiguous-001");
    let second_id = ClientOrderId::new("spot-batch-ambiguous-002");
    let orders = vec![
        add_spot_limit_order_to_cache(&cache, first_id),
        add_spot_limit_order_to_cache(&cache, second_id),
    ];

    client
        .submit_order_list(submit_order_list_command(
            "SPOT-BATCH-AMBIGUOUS",
            test_spot_instrument_id(),
            &orders,
        ))
        .unwrap();
    wait_for_count(&state.batch_submit_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| matches!(event, OrderEventAny::Rejected(_)))
        .await;
    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_spot_rest_batch_links_each_request_before_the_next_response() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::Mixed,
            ..Default::default()
        })
        .await;

    let first_id = ClientOrderId::from("spot-list-eth-001");
    let placed_id = ClientOrderId::from("spot-list-btc-001");
    let rejected_id = ClientOrderId::from("spot-list-btc-002");
    let eth = InstrumentId::from("ETH/USDT.KRAKEN");
    let btc = test_spot_instrument_id();

    let orders = [
        add_spot_limit_order_on_instrument_to_cache(&cache, first_id, eth),
        add_spot_limit_order_to_cache(&cache, placed_id),
        add_spot_limit_order_to_cache(&cache, rejected_id),
    ];

    let (release, released) = tokio::sync::oneshot::channel();
    hold_response_for_message(
        &state,
        "/0/private/AddOrderBatch",
        spot_sparse_order_frame(1, "S-SUBMIT"),
        released,
    )
    .await;

    client
        .submit_order_list(submit_order_list_command(
            "SPOT-LIST-PER-REQUEST",
            btc,
            &orders,
        ))
        .unwrap();

    let first = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Rejected(_))
        )
    })
    .await;

    release.send(()).expect("batch response was not held");

    let rejected = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Rejected(_))
        )
    })
    .await;

    state
        .ws_message_tx
        .send(spot_sparse_order_frame(1, "S-BATCH-0"))
        .unwrap();

    let second = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Rejected(_))
        )
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(first)) = first else {
        panic!("Unexpected placement event: {first:?}");
    };

    let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = rejected else {
        panic!("Unexpected rejection event: {rejected:?}");
    };

    let ExecutionEvent::Order(OrderEventAny::Accepted(second)) = second else {
        panic!("Unexpected placement event: {second:?}");
    };

    let ts_event = UnixNanos::from(1_767_225_601_000_000_000);
    assert_eq!(first.ts_event, ts_event);
    assert_eq!(second.ts_event, ts_event);
    assert_eq!(
        (
            first.client_order_id,
            first.venue_order_id,
            first.instrument_id
        ),
        (first_id, VenueOrderId::from("S-SUBMIT"), eth),
    );
    assert_eq!(rejected.client_order_id, rejected_id);
    assert_eq!(
        (
            second.client_order_id,
            second.venue_order_id,
            second.instrument_id
        ),
        (placed_id, VenueOrderId::from("S-BATCH-0"), btc),
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_mixed_batch_submit_rejects_only_affected_child() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::Mixed,
            ..Default::default()
        })
        .await;

    let placed_id = ClientOrderId::new("spot-batch-placed-001");
    let rejected_id = ClientOrderId::new("spot-batch-rejected-001");
    let orders = vec![
        add_spot_limit_order_to_cache(&cache, placed_id),
        add_spot_limit_order_to_cache(&cache, rejected_id),
    ];

    client
        .submit_order_list(submit_order_list_command(
            "SPOT-BATCH-MIXED",
            test_spot_instrument_id(),
            &orders,
        ))
        .unwrap();
    wait_for_count(&state.batch_submit_request_count, 1).await;

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == rejected_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, rejected_id);
            assert!(event.reason.contains("Insufficient funds"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if event.client_order_id == placed_id)
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_futures_whole_batch_submit_failure_does_not_reject_children() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    let first_id = ClientOrderId::new("futures-batch-ambiguous-001");
    let second_id = ClientOrderId::new("futures-batch-ambiguous-002");
    let orders = vec![
        add_limit_order_to_cache(&cache, first_id),
        add_limit_order_to_cache(&cache, second_id),
    ];

    client
        .submit_order_list(submit_order_list_command(
            "FUTURES-BATCH-AMBIGUOUS",
            test_instrument_id(),
            &orders,
        ))
        .unwrap();
    wait_for_count(&state.batch_submit_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| matches!(event, OrderEventAny::Rejected(_)))
        .await;
}

#[rstest]
#[tokio::test]
async fn test_futures_failed_batch_chunk_rejects_only_unsent_tail() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    let mut orders = Vec::new();
    let mut sent_ids = Vec::new();

    for index in 0..10 {
        let client_order_id = ClientOrderId::new(format!("futures-batch-sent-{index:02}"));
        sent_ids.push(client_order_id);
        orders.push(add_limit_order_to_cache(&cache, client_order_id));
    }

    let unsent_id = ClientOrderId::new("futures-batch-unsent-10");
    orders.push(add_limit_order_to_cache(&cache, unsent_id));

    client
        .submit_order_list(submit_order_list_command(
            "FUTURES-BATCH-CHUNK-FAILURE",
            test_instrument_id(),
            &orders,
        ))
        .unwrap();
    wait_for_count(&state.batch_submit_request_count, 1).await;

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == unsent_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, unsent_id);
            assert!(event.reason.contains("not sent after an earlier chunk"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if sent_ids.contains(&event.client_order_id))
    })
    .await;

    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 1);
}

/// When an error response lists no orders, only a code refusing the request itself rejects the
/// orders it carried. Any other answer leaves them unconfirmed, and neither sends the chunk behind
/// them.
#[rstest]
#[case::authentication(
    r#"{"result":"error","error":"authenticationError","serverTime":"2026-12-27T00:00:00.000Z"}"#,
    Some("authenticationError")
)]
#[case::nonce_below_threshold(
    r#"{"result":"error","error":"nonceBelowThreshold","errors":["nonceBelowThreshold"]}"#,
    Some("nonceBelowThreshold")
)]
#[case::nonce_duplicate(
    r#"{"result":"error","error":"nonceDuplicate"}"#,
    Some("nonceDuplicate")
)]
#[case::json(
    r#"{"result":"error","error":"Json Parse Error"}"#,
    Some("Json Parse Error")
)]
#[case::rate_limit(r#"{"result":"error","error":"apiLimitExceeded"}"#, None)]
#[case::cancel_only(r#"{"result":"error","error":"cancelOnly"}"#, None)]
#[case::invalid_argument(r#"{"result":"error","error":"invalidArgument"}"#, None)]
#[case::refusal_beside_a_server_error(
    r#"{"result":"error","error":"authenticationError","errors":["authenticationError","Server Error"]}"#,
    None
)]
#[case::refusal_beside_an_unreadable_item(
    r#"{"result":"error","error":"authenticationError","batchStatus":[{"order_tag":"0"}]}"#,
    None
)]
#[case::refusal_under_success(r#"{"result":"success","error":"authenticationError"}"#, None)]
#[case::empty_code(r#"{"result":"error","error":""}"#, None)]
#[case::no_code(r#"{"result":"error"}"#, None)]
#[case::success_without_items(r#"{"result":"success"}"#, None)]
#[tokio::test]
async fn test_futures_batch_error_response_rejects_only_on_a_request_refusal(
    #[case] body: &'static str,
    #[case] refusal: Option<&str>,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::Bodies([body; 2]),
            ..Default::default()
        })
        .await;

    let ids: Vec<_> = (0..11)
        .map(|index| ClientOrderId::new(format!("futures-batch-error-{index:02}")))
        .collect();
    let orders: Vec<_> = ids
        .iter()
        .map(|id| add_limit_order_to_cache(&cache, *id))
        .collect();
    let (sent, unsent) = ids.split_at(10);

    client
        .submit_order_list(submit_order_list_command(
            "FUTURES-BATCH-ERROR-RESPONSE",
            test_instrument_id(),
            &orders,
        ))
        .unwrap();

    let mut rejected = Vec::new();
    while rejected.last().is_none_or(|(id, _)| *id != unsent[0]) {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_)))
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = event else {
            unreachable!()
        };

        rejected.push((event.client_order_id, event.reason.to_string()));
    }

    let expected: Vec<_> = refusal
        .into_iter()
        .flat_map(|code| sent.iter().map(move |id| (*id, code)))
        .chain([(unsent[0], "Order not sent after an earlier chunk failed")])
        .map(|(id, reason)| {
            (
                id,
                format!("submit_order_list batch item rejected: {reason}"),
            )
        })
        .collect();

    assert_eq!(rejected, expected);
    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 1);
    assert_no_order_event_matching(&mut rx, |event| matches!(event, OrderEventAny::Rejected(_)))
        .await;
}

/// A refused request rejects its own orders and leaves alone those an earlier chunk placed.
#[rstest]
#[tokio::test]
async fn test_futures_batch_request_refusal_rejects_only_its_own_chunk() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::Bodies([
                r#"{"result":"success","batchStatus":[{"order_tag":"0","status":"placed"},{"order_tag":"1","status":"placed"},{"order_tag":"2","status":"placed"},{"order_tag":"3","status":"placed"},{"order_tag":"4","status":"placed"},{"order_tag":"5","status":"placed"},{"order_tag":"6","status":"placed"},{"order_tag":"7","status":"placed"},{"order_tag":"8","status":"placed"},{"order_tag":"9","status":"placed"}]}"#,
                r#"{"result":"error","error":"nonceBelowThreshold"}"#,
            ]),
            ..Default::default()
        })
        .await;

    let ids: Vec<_> = (0..21)
        .map(|index| ClientOrderId::new(format!("futures-batch-refusal-{index:02}")))
        .collect();
    let orders: Vec<_> = ids
        .iter()
        .map(|id| add_limit_order_to_cache(&cache, *id))
        .collect();

    client
        .submit_order_list(submit_order_list_command(
            "FUTURES-BATCH-REFUSAL",
            test_instrument_id(),
            &orders,
        ))
        .unwrap();

    for (index, id) in ids.iter().enumerate().skip(10) {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_)))
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = event else {
            unreachable!()
        };

        let reason = if index < 20 {
            "nonceBelowThreshold"
        } else {
            "Order not sent after an earlier chunk failed"
        };

        assert_eq!(event.client_order_id, *id);
        assert_eq!(
            event.reason.to_string(),
            format!("submit_order_list batch item rejected: {reason}")
        );
    }

    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 2);
    assert_no_order_event_matching(&mut rx, |event| matches!(event, OrderEventAny::Rejected(_)))
        .await;
}

#[rstest]
#[tokio::test]
async fn test_futures_mixed_batch_submit_correlates_rejection_by_order_tag() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::Mixed,
            ..Default::default()
        })
        .await;

    let placed_id = ClientOrderId::new("futures-batch-placed-001");
    let rejected_id = ClientOrderId::new("futures-batch-rejected-001");
    let orders = vec![
        add_limit_order_to_cache(&cache, placed_id),
        add_limit_order_to_cache(&cache, rejected_id),
    ];

    client
        .submit_order_list(submit_order_list_command(
            "FUTURES-BATCH-MIXED",
            test_instrument_id(),
            &orders,
        ))
        .unwrap();
    wait_for_count(&state.batch_submit_request_count, 1).await;

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == rejected_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, rejected_id);
            assert!(event.reason.contains("insufficientAvailableFunds"));
        }
        other => panic!("Expected OrderRejected event, was {other:?}"),
    }

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Rejected(event) if event.client_order_id == placed_id)
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_futures_unknown_batch_status_does_not_reject_children() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_submit: BatchSubmitResponse::UnknownStatus,
            ..Default::default()
        })
        .await;

    let first_id = ClientOrderId::new("futures-batch-unknown-001");
    let second_id = ClientOrderId::new("futures-batch-unknown-002");
    let orders = vec![
        add_limit_order_to_cache(&cache, first_id),
        add_limit_order_to_cache(&cache, second_id),
    ];

    client
        .submit_order_list(submit_order_list_command(
            "FUTURES-BATCH-UNKNOWN",
            test_instrument_id(),
            &orders,
        ))
        .unwrap();
    wait_for_count(&state.batch_submit_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| matches!(event, OrderEventAny::Rejected(_)))
        .await;
    assert_eq!(state.batch_submit_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_spot_local_cancel_validation_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("spot-local-cancel-invalid-test-001");
    add_spot_limit_order_to_cache(&cache, client_order_id);

    let command = CancelOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        InstrumentId::from("UNKNOWN.KRAKEN"),
        client_order_id,
        Some(VenueOrderId::from("SPOT-SINGLE")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(command).unwrap();

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    assert_eq!(state.cancel_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::server_error(SingleCancelResponse::AmbiguousFailure)]
#[case::unauthorized(SingleCancelResponse::AuthenticationFailure(StatusCode::UNAUTHORIZED))]
#[case::forbidden(SingleCancelResponse::AuthenticationFailure(StatusCode::FORBIDDEN))]
#[tokio::test]
async fn test_spot_ambiguous_single_cancel_failure_emits_no_refusal(
    #[case] response: SingleCancelResponse,
) {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            single_cancel: response,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("spot-ambiguous-cancel-test-001");
    add_spot_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(spot_cancel_order_command(
            client_order_id,
            VenueOrderId::from("SPOT-SINGLE"),
        ))
        .unwrap();

    wait_for_count(&state.cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelDenied(event) if event.client_order_id == client_order_id
        ) || matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_spot_non_order_api_cancel_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            single_cancel: SingleCancelResponse::NonOrderApiError,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("spot-rate-limit-cancel-test-001");
    add_spot_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(spot_cancel_order_command(
            client_order_id,
            VenueOrderId::from("SPOT-SINGLE"),
        ))
        .unwrap();

    wait_for_count(&state.cancel_request_count, 1).await;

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
async fn test_spot_explicit_single_cancel_api_error_emits_cancel_rejected() {
    let (client, mut rx, cache, _state) =
        connected_spot_client_with_command_responses(CommandResponses {
            single_cancel: SingleCancelResponse::StructuredReject,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("spot-venue-cancel-reject-test-001");
    add_spot_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(spot_cancel_order_command(
            client_order_id,
            VenueOrderId::from("SPOT-SINGLE"),
        ))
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
            assert!(event.reason.contains("Unknown order"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_spot_whole_batch_cancel_failure_does_not_emit_one_reject_per_order() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    let first_client_order_id = ClientOrderId::new("spot-batch-cancel-whole-fail-001");
    let second_client_order_id = ClientOrderId::new("spot-batch-cancel-whole-fail-002");
    add_spot_limit_order_to_cache(&cache, first_client_order_id);
    add_spot_limit_order_to_cache(&cache, second_client_order_id);

    client
        .batch_cancel_orders(spot_batch_cancel_command(vec![
            spot_cancel_order_command(first_client_order_id, VenueOrderId::from("SPOT-BATCH-1")),
            spot_cancel_order_command(second_client_order_id, VenueOrderId::from("SPOT-BATCH-2")),
        ]))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_spot_whole_cancel_all_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    // Cancel-all now selects open orders and cancels them by id, so the cache needs one.
    let order = add_spot_limit_order_to_cache(&cache, ClientOrderId::new("cancel-all-whole-001"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-WHOLE");

    client
        .cancel_all_orders(spot_cancel_all_orders_command())
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

/// Futures side-filtered cancellation goes through the explicit-id batch path.
///
/// The unsided path keeps its symbol-scoped bulk cancellation, which is already correct.
#[rstest]
#[tokio::test]
async fn test_futures_cancel_all_side_filter_uses_batch_path() {
    let (client, _rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let order = add_limit_order_to_cache(&cache, ClientOrderId::new("futures-side-001"));
    set_venue_order_id_on_cached_order(&cache, &order, "V-FUT-BUY");

    client
        .cancel_all_orders(cancel_all_orders_command_with_side(Some(OrderSide::Buy)))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    assert_eq!(
        state.cancel_request_count.load(Ordering::Relaxed),
        0,
        "side-filtered cancellation must not send per-order cancels"
    );
}

/// Returns the `orders` and `cl_ord_ids` arrays from the captured batch-cancel body.
///
/// Kraken keys transaction IDs and client order IDs separately, so a test that only looks for the
/// identifier anywhere in the body would pass even if it were sent in the wrong field.
async fn captured_batch_cancel_fields(state: &TestServerState) -> (Vec<String>, Vec<String>) {
    let body = state
        .last_batch_cancel_body
        .lock()
        .await
        .clone()
        .expect("batch cancel body");
    let value: Value = serde_json::from_str(&body).expect("batch cancel body is JSON");
    let read = |key: &str| -> Vec<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
    };

    (read("orders"), read("cl_ord_ids"))
}

/// Cancel-all must reach an order the venue may already hold while the cache still records it
/// as submitted, without widening beyond the requested instrument.
#[rstest]
#[tokio::test]
async fn test_spot_cancel_all_includes_submitted_orders_within_instrument_scope() {
    let (client, _rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    // Submitted, so not open: the venue may already hold it.
    let submitted = add_spot_limit_order_to_cache(&cache, ClientOrderId::new("submitted-001"));
    mark_cached_order_submitted(&cache, &submitted);

    // Submitted on another instrument, which the request never named.
    let other = add_spot_limit_order_on_instrument_to_cache(
        &cache,
        ClientOrderId::new("submitted-other"),
        InstrumentId::from("ETH/USDT.KRAKEN"),
    );
    mark_cached_order_submitted(&cache, &other);

    client
        .cancel_all_orders(spot_cancel_all_orders_command())
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    let (orders, cl_ord_ids) = captured_batch_cancel_fields(&state).await;

    // A submitted order has no venue ID yet, so Kraken requires it under `cl_ord_ids`.
    assert!(
        cl_ord_ids.iter().any(|i: &String| i == "submitted-001"),
        "a submitted order must be cancelled by client order ID: orders={orders:?} cl_ord_ids={cl_ord_ids:?}"
    );
    assert!(
        !orders.iter().any(|i: &String| i == "submitted-001"),
        "a client order ID must not be sent as a transaction ID: orders={orders:?}"
    );
    assert!(
        !orders.iter().any(|i: &String| i == "submitted-other")
            && !cl_ord_ids.iter().any(|i: &String| i == "submitted-other"),
        "another instrument must stay untouched: orders={orders:?} cl_ord_ids={cl_ord_ids:?}"
    );
}

/// Futures side-filtered cancellation submits the matching IDs only, and a per-order rejection
/// carries the strategy that owns the order.
#[rstest]
#[tokio::test]
async fn test_futures_cancel_all_submits_ids_and_preserves_owning_strategy() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::Mixed,
            ..Default::default()
        })
        .await;

    let strategy_ok = StrategyId::from("S-101");
    let strategy_rejected = StrategyId::from("S-202");

    // Two buy orders on the requested instrument, owned by different strategies. The mock
    // cancels V-BATCH-OK and rejects V-BATCH-REJECT.
    let ok = add_futures_limit_order_to_cache(
        &cache,
        ClientOrderId::new("fut-ok-001"),
        test_instrument_id(),
        OrderSide::Buy,
        strategy_ok,
    );
    set_venue_order_id_on_cached_order(&cache, &ok, "V-BATCH-OK");

    let rejected = add_futures_limit_order_to_cache(
        &cache,
        ClientOrderId::new("fut-reject-001"),
        test_instrument_id(),
        OrderSide::Buy,
        strategy_rejected,
    );
    set_venue_order_id_on_cached_order(&cache, &rejected, "V-BATCH-REJECT");

    // Opposite side on the same instrument.
    let sell = add_futures_limit_order_to_cache(
        &cache,
        ClientOrderId::new("fut-sell-001"),
        test_instrument_id(),
        OrderSide::Sell,
        strategy_ok,
    );
    set_venue_order_id_on_cached_order(&cache, &sell, "V-FUT-SELL");

    // A different instrument.
    let other = add_futures_limit_order_to_cache(
        &cache,
        ClientOrderId::new("fut-other-001"),
        InstrumentId::from("PI_ETHUSD.KRAKEN"),
        OrderSide::Buy,
        strategy_ok,
    );
    set_venue_order_id_on_cached_order(&cache, &other, "V-FUT-OTHER");

    client
        .cancel_all_orders(cancel_all_orders_command_with_side(Some(OrderSide::Buy)))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    let body = state
        .last_batch_cancel_body
        .lock()
        .await
        .clone()
        .expect("batch cancel body");
    assert!(body.contains("V-BATCH-OK"), "body: {body}");
    assert!(body.contains("V-BATCH-REJECT"), "body: {body}");
    assert!(
        !body.contains("V-FUT-SELL"),
        "the opposite side must be untouched: {body}"
    );
    assert!(
        !body.contains("V-FUT-OTHER"),
        "another instrument must be untouched: {body}"
    );

    let event = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected))
                if rejected.client_order_id == ClientOrderId::new("fut-reject-001")
        )
    })
    .await;

    match event {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
            assert_eq!(
                rejected.strategy_id, strategy_rejected,
                "the rejection must carry the strategy that owns the order"
            );
        }
        other => panic!("expected a cancel rejection, was {other:?}"),
    }
}

/// An unsided cancel-all must stay scoped to the instrument it names.
///
/// Kraken's account-wide `CancelAll` ignores the instrument, so it could cancel orders the
/// request never named.
#[rstest]
#[tokio::test]
async fn test_spot_cancel_all_unsided_scopes_to_requested_instrument() {
    let (client, _rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    let target = add_spot_limit_order_to_cache(&cache, ClientOrderId::new("scoped-target-001"));
    set_venue_order_id_on_cached_order(&cache, &target, "V-TARGET");

    let other = add_spot_limit_order_on_instrument_to_cache(
        &cache,
        ClientOrderId::new("scoped-other-001"),
        InstrumentId::from("ETH/USDT.KRAKEN"),
    );
    set_venue_order_id_on_cached_order(&cache, &other, "V-OTHER");

    client
        .cancel_all_orders(spot_cancel_all_orders_command())
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    let (orders, cl_ord_ids) = captured_batch_cancel_fields(&state).await;

    // An accepted order carries a venue ID, which Kraken expects under `orders`.
    assert!(
        orders.iter().any(|i: &String| i == "V-TARGET"),
        "orders={orders:?} cl_ord_ids={cl_ord_ids:?}"
    );
    assert!(
        !cl_ord_ids.iter().any(|i: &String| i == "V-TARGET"),
        "a transaction ID must not be sent as a client order ID: cl_ord_ids={cl_ord_ids:?}"
    );
    assert!(
        !orders.iter().any(|i: &String| i == "V-OTHER"),
        "an order on another instrument must be untouched: orders={orders:?}"
    );
    assert_eq!(
        state.cancel_all_request_count.load(Ordering::Relaxed),
        0,
        "account-wide CancelAll must not be used"
    );
}

/// A side-filtered cancel-all submits only the matching side, through the batch path.
#[rstest]
#[tokio::test]
async fn test_spot_cancel_all_side_filter_selects_only_that_side() {
    let (client, _rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    let buy = add_spot_limit_order_with_side_to_cache(
        &cache,
        ClientOrderId::new("side-buy-001"),
        test_spot_instrument_id(),
        OrderSide::Buy,
    );
    set_venue_order_id_on_cached_order(&cache, &buy, "V-BUY");

    let sell = add_spot_limit_order_with_side_to_cache(
        &cache,
        ClientOrderId::new("side-sell-001"),
        test_spot_instrument_id(),
        OrderSide::Sell,
    );
    set_venue_order_id_on_cached_order(&cache, &sell, "V-SELL");

    client
        .cancel_all_orders(spot_cancel_all_orders_command_with_side(Some(
            OrderSide::Sell,
        )))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    let body = state
        .last_batch_cancel_body
        .lock()
        .await
        .clone()
        .expect("batch cancel body");
    assert!(body.contains("V-SELL"), "body: {body}");
    assert!(
        !body.contains("V-BUY"),
        "the opposite side must be untouched: {body}"
    );
}

/// With nothing to cancel the adapter must not send a request at all.
#[rstest]
#[tokio::test]
async fn test_spot_cancel_all_without_matching_orders_sends_no_request() {
    let (client, _rx, _cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    client
        .cancel_all_orders(spot_cancel_all_orders_command())
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    assert_eq!(state.batch_cancel_request_count.load(Ordering::Relaxed), 0);
    assert_eq!(state.cancel_all_request_count.load(Ordering::Relaxed), 0);
}

/// Selected ids are chunked at the venue batch limit.
#[rstest]
#[tokio::test]
async fn test_spot_cancel_all_chunks_at_venue_batch_limit() {
    let (client, _rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses::default()).await;

    for i in 0..51 {
        let order = add_spot_limit_order_to_cache(&cache, ClientOrderId::new(format!("chunk-{i}")));
        set_venue_order_id_on_cached_order(&cache, &order, &format!("V-CHUNK-{i}"));
    }

    client
        .cancel_all_orders(spot_cancel_all_orders_command())
        .unwrap();

    // 51 selected ids exceed the 50-order venue limit, so two requests are sent.
    wait_for_count(&state.batch_cancel_request_count, 2).await;
}

/// A partial batch result is left to reconciliation rather than rejecting individual orders.
#[rstest]
#[tokio::test]
async fn test_spot_cancel_all_partial_result_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, state) =
        connected_spot_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::Mixed,
            ..Default::default()
        })
        .await;

    for i in 0..2 {
        let order =
            add_spot_limit_order_to_cache(&cache, ClientOrderId::new(format!("partial-{i}")));
        set_venue_order_id_on_cached_order(&cache, &order, &format!("V-PARTIAL-{i}"));
    }

    client
        .cancel_all_orders(spot_cancel_all_orders_command())
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[case::server_error(SingleCancelResponse::AmbiguousFailure)]
#[case::unauthorized(SingleCancelResponse::AuthenticationFailure(StatusCode::UNAUTHORIZED))]
#[case::forbidden(SingleCancelResponse::AuthenticationFailure(StatusCode::FORBIDDEN))]
#[tokio::test]
async fn test_ambiguous_single_cancel_failure_emits_no_refusal(
    #[case] response: SingleCancelResponse,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            single_cancel: response,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-cancel-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(cancel_order_command(
            client_order_id,
            VenueOrderId::from("V-SINGLE"),
        ))
        .unwrap();

    wait_for_count(&state.cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelDenied(event) if event.client_order_id == client_order_id
        ) || matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[derive(PartialEq)]
enum FuturesFillStream {
    Continuous,
    SocketDrop,
    ExplicitReconnect,
    SnapshotAfterPlacement,
}

#[rstest]
#[case::continuous(FuturesFillStream::Continuous)]
#[case::socket_drop(FuturesFillStream::SocketDrop)]
#[case::explicit_reconnect(FuturesFillStream::ExplicitReconnect)]
#[case::snapshot_after_placement(FuturesFillStream::SnapshotAfterPlacement)]
#[tokio::test]
async fn test_futures_partial_fill_update_without_echo_uses_the_ready_stream(
    #[case] stream: FuturesFillStream,
) {
    let fills_snapshot = r#"{"feed":"fills_snapshot","fills":[]}"#;
    let continuous = stream == FuturesFillStream::Continuous;
    let (mut client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;
    let client_order_id = ClientOrderId::new("reconnect-partial");
    let venue_order_id = VenueOrderId::new("F-RECONNECT-PARTIAL");
    let instrument_id = test_instrument_id();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("5"))
        .price(Price::from("50000"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client.submit_order(submit_order_command(&order)).unwrap();

    wait_for_count(&state.submit_request_count, 1).await;
    wait_for_count(&state.ws_fills_subscription_count, 1).await;
    if stream != FuturesFillStream::SnapshotAfterPlacement {
        state
            .ws_message_tx
            .send(fills_snapshot.to_string())
            .unwrap();
    }

    let mut delta: Value =
        serde_json::from_str(&load_test_data("ws_futures_open_orders_delta.json")).unwrap();
    delta["order"]["qty"] = json!(5);
    delta["order"]["limit_price"] = json!(50000);
    delta["order"]["direction"] = json!(0);
    delta["order"]["order_id"] = json!(venue_order_id.as_str());
    delta["order"]["cli_ord_id"] = json!(client_order_id.as_str());
    state.ws_message_tx.send(delta.to_string()).unwrap();

    let accepted = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Accepted(_)))
    })
    .await;

    match stream {
        FuturesFillStream::SocketDrop => {
            state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
            wait_for_count(&state.ws_fills_subscription_count, 2).await;
        }
        FuturesFillStream::ExplicitReconnect => {
            client.disconnect().await.unwrap();
            client.connect().await.unwrap();
            wait_for_count(&state.ws_fills_subscription_count, 2).await;
        }
        FuturesFillStream::Continuous | FuturesFillStream::SnapshotAfterPlacement => {}
    }

    if !continuous {
        state
            .ws_message_tx
            .send(fills_snapshot.to_string())
            .unwrap();
    }

    let cumulative = if continuous { 1 } else { 2 };
    let remaining = 5 - cumulative;
    let mut fills: Value =
        serde_json::from_str(&load_test_data("ws_futures_fills_delta.json")).unwrap();
    let fill = &mut fills["fills"][0];
    fill["instrument"] = json!(instrument_id.symbol.as_str());
    fill["qty"] = json!(1);
    fill["price"] = json!(49999);
    fill["remaining_order_qty"] = json!(remaining);
    fill["order_id"] = json!(venue_order_id.as_str());
    fill["cli_ord_id"] = json!(client_order_id.as_str());

    delta["order"]["qty"] = json!(remaining);
    delta["order"]["filled"] = json!(cumulative);
    delta["order"].as_object_mut().unwrap().remove("cli_ord_id");
    delta["reason"] = json!("partial_fill");
    let messages = if continuous {
        [delta.to_string(), fills.to_string()]
    } else {
        [fills.to_string(), delta.to_string()]
    };

    for message in messages {
        state.ws_message_tx.send(message).unwrap();
    }

    let filled = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Filled(_))
                | ExecutionEvent::Report(ExecutionReport::Order(_))
        )
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted else {
        unreachable!();
    };

    let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled else {
        panic!("Expected a trade from the fills stream, was {filled:?}");
    };

    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(accepted.venue_order_id, venue_order_id);
    assert_eq!(filled.client_order_id, client_order_id);
    assert_eq!(filled.venue_order_id, venue_order_id);
    assert_eq!(filled.last_qty, Quantity::from("1"));

    if !continuous {
        let report = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
        })
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = report else {
            unreachable!();
        };

        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.quantity, Quantity::from("5"));
        assert_eq!(report.filled_qty, Quantity::from("2"));
    }
}

#[rstest]
#[case(SingleCancelResponse::Success)]
#[case(SingleCancelResponse::StructuredReject)]
#[tokio::test]
async fn test_futures_held_cancel_waits_for_its_stream_fill(
    #[case] cancel_response: SingleCancelResponse,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            single_cancel: cancel_response,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("held-cancel-stream");
    let venue_order_id = VenueOrderId::from("F-HELD-CANCEL");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2"))
        .price(Price::from("50000"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client.submit_order(submit_order_command(&order)).unwrap();
    recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_)))
    })
    .await;

    wait_for_count(&state.submit_request_count, 1).await;
    client
        .cancel_order(cancel_order_command(client_order_id, venue_order_id))
        .unwrap();
    wait_for_count(&state.cancel_request_count, 1).await;

    if matches!(cancel_response, SingleCancelResponse::StructuredReject) {
        let event = recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) = event else {
            unreachable!();
        };

        assert_eq!(rejected.client_order_id, client_order_id);
        assert_eq!(rejected.venue_order_id, Some(venue_order_id));
        assert!(rejected.reason.contains("notFound"));
    }

    let mut removal: Value =
        serde_json::from_str(&load_test_data("ws_futures_open_orders_delta.json")).unwrap();
    removal["order"]["qty"] = json!(2);
    removal["order"]["filled"] = json!(1);
    removal["order"]["order_id"] = json!(venue_order_id.as_str());
    removal["order"]["cli_ord_id"] = json!(client_order_id.as_str());
    removal["is_cancel"] = json!(true);
    removal["reason"] = json!("cancelled_by_user");
    state.ws_message_tx.send(removal.to_string()).unwrap();

    let mut fills: Value =
        serde_json::from_str(&load_test_data("ws_futures_fills_delta.json")).unwrap();
    let fill = &mut fills["fills"][0];
    fill["instrument"] = json!("PI_XBTUSD");
    fill["qty"] = json!(1);
    fill["price"] = json!(49999);
    fill["fee_paid"] = json!("0.05");
    fill["order_id"] = json!(venue_order_id.as_str());
    fill["cli_ord_id"] = json!(client_order_id.as_str());
    state.ws_message_tx.send(fills.to_string()).unwrap();

    let mut events = Vec::new();

    for _ in 0..3 {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(event) if event.client_order_id() == client_order_id)
        })
        .await;

        events.push(event);
    }

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = &events[0] else {
        panic!("expected Accepted first, was {:?}", events[0]);
    };

    let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] else {
        panic!("expected Filled second, was {:?}", events[1]);
    };

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[2] else {
        panic!("expected Canceled last, was {:?}", events[2]);
    };

    assert_eq!(accepted.venue_order_id, venue_order_id);
    assert_eq!(filled.venue_order_id, venue_order_id);
    assert_eq!(filled.last_qty, Quantity::from("1"));
    assert_eq!(filled.last_px, Price::from("49999"));
    assert_eq!(filled.commission, Some(Money::from("0.05 USD")));
    assert_eq!(canceled.venue_order_id, Some(venue_order_id));
    assert_eq!(canceled.reason.as_deref(), Some("cancelled_by_user"));
    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
    assert_eq!(state.cancel_request_count.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_explicit_structured_single_cancel_rejection_emits_cancel_rejected() {
    let (client, mut rx, cache, _state) =
        connected_client_with_command_responses(CommandResponses {
            single_cancel: SingleCancelResponse::StructuredReject,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-cancel-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(cancel_order_command(
            client_order_id,
            VenueOrderId::from("V-SINGLE"),
        ))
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
            assert!(event.reason.contains("notFound"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

/// Kraken answers `filled` for an order it found completely filled and could not cancel, so the
/// cancel is refused as it is for `notFound`.
#[rstest]
#[tokio::test]
async fn test_futures_cancel_of_a_filled_order_emits_cancel_rejected() {
    let (client, mut rx, cache, _state) =
        connected_client_with_command_responses(CommandResponses {
            single_cancel: SingleCancelResponse::Body(
                r#"{"result":"success","cancelStatus":{"status":"filled","order_id":"V-SINGLE","orderEvents":[]},"serverTime":"2026-12-27T00:00:00.000Z"}"#,
            ),
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("cancel-filled-001");
    add_limit_order_to_cache(&cache, client_order_id);
    let command = cancel_order_command(client_order_id, VenueOrderId::from("V-SINGLE"));
    let cause = command.command_id;

    client.cancel_order(command).unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
        )
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) = event else {
        unreachable!()
    };

    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.causation_id, Some(cause));
    assert_eq!(
        event.reason.as_str(),
        "cancel-order rejected: status=filled"
    );
}

/// An error response to a cancel does not say what became of the order, whatever its code.
#[rstest]
#[tokio::test]
async fn test_futures_cancel_error_response_emits_no_refusal(
    #[values(
        r#"{"result":"error","error":"authenticationError"}"#,
        r#"{"result":"error","error":"notFound"}"#
    )]
    body: &'static str,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            single_cancel: SingleCancelResponse::Body(body),
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("cancel-error-response-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(cancel_order_command(
            client_order_id,
            VenueOrderId::from("V-SINGLE"),
        ))
        .unwrap();
    wait_for_count(&state.cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelDenied(_) | OrderEventAny::CancelRejected(_)
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_local_cancel_validation_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-cancel-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let command = CancelOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        InstrumentId::from("UNKNOWN.KRAKEN"),
        client_order_id,
        Some(VenueOrderId::from("V-SINGLE")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(command).unwrap();

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    assert_eq!(state.cancel_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_local_validation_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("batch-local-cancel-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let command = CancelOrder::new(
        test_trader_id(),
        Some(*KRAKEN_CLIENT_ID),
        test_strategy_id(),
        InstrumentId::from("UNKNOWN.KRAKEN"),
        client_order_id,
        Some(VenueOrderId::from("V-BATCH-LOCAL")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client
        .batch_cancel_orders(BatchCancelOrders::new(
            test_trader_id(),
            Some(*KRAKEN_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            vec![command],
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;

    assert_eq!(state.batch_cancel_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_whole_batch_cancel_failure_does_not_emit_one_reject_per_order() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    let first_client_order_id = ClientOrderId::new("batch-cancel-whole-fail-001");
    let second_client_order_id = ClientOrderId::new("batch-cancel-whole-fail-002");
    add_limit_order_to_cache(&cache, first_client_order_id);
    add_limit_order_to_cache(&cache, second_client_order_id);

    client
        .batch_cancel_orders(batch_cancel_command(vec![
            cancel_order_command(first_client_order_id, VenueOrderId::from("V-BATCH-1")),
            cancel_order_command(second_client_order_id, VenueOrderId::from("V-BATCH-2")),
        ]))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_mixed_per_item_batch_cancel_result_rejects_only_failed_item() {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::Mixed,
            ..Default::default()
        })
        .await;

    let ok_client_order_id = ClientOrderId::new("batch-cancel-ok-001");
    let reject_client_order_id = ClientOrderId::new("batch-cancel-reject-001");
    add_limit_order_to_cache(&cache, ok_client_order_id);
    add_limit_order_to_cache(&cache, reject_client_order_id);

    client
        .batch_cancel_orders(batch_cancel_command(vec![
            cancel_order_command(ok_client_order_id, VenueOrderId::from("V-BATCH-OK")),
            cancel_order_command(reject_client_order_id, VenueOrderId::from("V-BATCH-REJECT")),
        ]))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event))
                if event.client_order_id == reject_client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, reject_client_order_id);
            assert!(event.reason.contains("notFound"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == ok_client_order_id
        )
    })
    .await;
}

/// A `filled` item refuses its own cancel and leaves the items beside it readable.
#[rstest]
#[tokio::test]
async fn test_futures_batch_cancel_of_a_filled_order_rejects_each_refused_item() {
    let (client, mut rx, cache, _state) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::Body(
                r#"{"result":"success","batchStatus":[{"order_id":"V-BATCH-0","status":"cancelled"},{"order_id":"V-BATCH-1","status":"filled"},{"order_id":"V-BATCH-2","status":"notFound"}]}"#,
            ),
            ..Default::default()
        })
        .await;

    let ids: Vec<_> = (0..3)
        .map(|index| ClientOrderId::new(format!("batch-cancel-filled-{index}")))
        .collect();
    let cancels = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            add_limit_order_to_cache(&cache, *id);
            cancel_order_command(*id, VenueOrderId::from(format!("V-BATCH-{index}").as_str()))
        })
        .collect();

    client
        .batch_cancel_orders(batch_cancel_command(cancels))
        .unwrap();

    for (id, status) in [(ids[1], "filled"), (ids[2], "notFound")] {
        let event = recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) = event else {
            unreachable!()
        };

        assert_eq!(event.client_order_id, id);
        assert_eq!(
            event.reason.to_string(),
            format!("batch-cancel rejected: status={status}")
        );
    }

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

/// A cancel of an order without a venue order ID is sent, and rejected, by its full client order
/// ID, which the venue echoes on the rejected item, so the rejection reaches that order.
#[rstest]
#[tokio::test]
async fn test_batch_cancel_rejection_by_client_order_id_reaches_its_order(
    #[values(1, 2)] count: usize,
) {
    let (client, mut rx, cache, state) =
        connected_client_with_command_responses(CommandResponses {
            batch_cancel: BatchCancelResponse::RejectedByClientOrderId,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new(LONG_CLIENT_ORDER_ID);
    add_limit_order_to_cache(&cache, client_order_id);
    let mut cancel = cancel_order_command(client_order_id, VenueOrderId::from("V-UNUSED"));
    cancel.venue_order_id = None;

    let cancels: Vec<_> = (0..count)
        .map(|_| {
            let mut command = cancel.clone();
            command.command_id = UUID4::new();
            command
        })
        .collect();

    let causes: Vec<_> = cancels.iter().map(|cmd| cmd.command_id).collect();
    client
        .batch_cancel_orders(batch_cancel_command(cancels))
        .unwrap();

    wait_for_count(&state.batch_cancel_request_count, 1).await;

    for cause in causes {
        let event = recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) = event else {
            unreachable!()
        };

        assert_eq!(event.trader_id, test_trader_id());
        assert_eq!(event.strategy_id, test_strategy_id());
        assert_eq!(event.instrument_id, test_instrument_id());
        assert_eq!(event.client_order_id, client_order_id);
        assert_eq!(event.account_id, Some(test_account_id()));
        assert_eq!(event.venue_order_id, None);
        assert_eq!(event.causation_id, Some(cause));
        assert_eq!(
            event.reason.as_str(),
            "batch-cancel rejected: status=notFound"
        );
        assert!(!event.reconciliation);
    }

    assert_eq!(
        state.batch_cancel_request_count.load(Ordering::Relaxed),
        count
    );
}

#[rstest]
#[tokio::test]
async fn test_whole_cancel_all_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, _cache, state) =
        connected_client_with_command_responses(CommandResponses {
            cancel_all: BatchCancelResponse::WholeFailure,
            ..Default::default()
        })
        .await;

    client
        .cancel_all_orders(cancel_all_orders_command())
        .unwrap();

    wait_for_count(&state.cancel_all_request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

/// An order another client places while the node runs reconciles from its executions frames: the
/// engine creates it, fills it with its own trade's ID and fee, and books it to the EXTERNAL
/// position. An amendment to a trigger the adapter cannot read leaves the fill applied once.
#[rstest]
#[case::market_sell(
    CAPTURED_MARKET_ORDER_ID,
    None,
    OrderType::Market,
    None,
    "TCAP15-MARKT-000015",
    dec!(0.009121),
    PositionSide::Short
)]
#[case::stop_loss_limit_buy(
    CAPTURED_STOP_ORDER_ID,
    None,
    OrderType::StopLimit,
    Some(true),
    "TCAP14-STLMT-000014",
    dec!(0.009122),
    PositionSide::Long
)]
#[case::stop_loss_limit_buy_amended_to_relative_trigger(
    CAPTURED_STOP_ORDER_ID,
    Some(json!({"reference": "last", "price": 1.0, "price_type": "pct"})),
    OrderType::StopLimit,
    Some(true),
    "TCAP14-STLMT-000014",
    dec!(0.009122),
    PositionSide::Long
)]
fn test_spot_external_orders_reconcile_filled_with_their_fills(
    #[case] order_id: &str,
    #[case] amended_triggers: Option<Value>,
    #[case] order_type: OrderType,
    #[case] triggered: Option<bool>,
    #[case] trade_id: &str,
    #[case] fee: Decimal,
    #[case] position_side: PositionSide,
) {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let mut frames = captured_spot_frames(order_id);
    if let Some(triggers) = amended_triggers {
        let mut amended = serde_json::to_value(&frames[0]).unwrap();
        amended["exec_type"] = json!("amended");
        amended["order_status"] = json!("new");
        amended["triggers"] = triggers;
        frames.insert(1, serde_json::from_value(amended).unwrap());
    }

    let events = dispatch_spot_frames(&frames, &WsDispatchState::new(), &instrument);
    assert!(
        events
            .iter()
            .flatten()
            .all(|event| matches!(event, ExecutionEvent::Report(_)))
    );
    replay_spot_events(&harness, events);

    let cache = harness.cache().borrow();
    let orders = cache.orders(None, None, None, None, None);
    assert_eq!(orders.len(), 1);
    let order = &orders[0];
    assert_eq!(
        (
            order.client_order_id(),
            order.order_type(),
            order.status(),
            order.filled_qty(),
            order.is_triggered(),
            order.tags(),
        ),
        (
            ClientOrderId::from(order_id),
            order_type,
            OrderStatus::Filled,
            Quantity::from("5.00000000"),
            triggered,
            None,
        ),
    );
    assert_eq!(order.trade_ids(), vec![&TradeId::from(trade_id)]);
    assert_eq!(
        order.commissions().values().copied().collect::<Vec<_>>(),
        vec![Money::from_decimal(fee, Currency::EUR()).unwrap()],
    );

    let position_id = order.position_id().expect("filled order has a position ID");
    let position = cache.position(&position_id).expect("external position");
    assert_eq!(position.account_id, test_account_id());
    assert_eq!(position.instrument_id, instrument.id());
    assert_eq!(position.strategy_id, StrategyId::external());
    assert_eq!(
        (position.is_open(), position.side, position.quantity),
        (true, position_side, Quantity::from("5.00000000")),
    );
}

/// An engine harness for `usdc_eur_pair` with a cash account holding 100 EUR and 100 USDC.
fn usdc_eur_harness() -> ExecutionHarness {
    let harness = ExecutionHarness::new(
        test_trader_id(),
        *KRAKEN_CLIENT_ID,
        test_account_id(),
        usdc_eur_pair(),
    );

    let balance = |currency: &str| {
        let total = Money::from(format!("100 {currency}").as_str());
        AccountBalance::new(total, Money::new(0.0, total.currency), total)
    };

    let account_state = AccountState::new(
        test_account_id(),
        AccountType::Cash,
        vec![balance("EUR"), balance("USDC")],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::from_events(&[account_state]).unwrap();
    harness.cache().borrow_mut().add_account(account).unwrap();
    harness
}

/// Reconciles each report in `events` in the harness's engine and processes each order event.
fn replay_spot_events(harness: &ExecutionHarness, events: Vec<Vec<ExecutionEvent>>) {
    for event in events.into_iter().flatten() {
        match event {
            ExecutionEvent::Report(report) => harness
                .exec_engine()
                .borrow_mut()
                .reconcile_execution_report(&report),
            ExecutionEvent::Order(event) => harness.exec_engine().borrow_mut().process(&event),
            other => panic!("expected a report or an order event, received {other:?}"),
        }
    }
}

/// An executions frame from its JSON fields.
fn spot_frame(fields: Value) -> KrakenWsExecutionData {
    serde_json::from_value(fields).unwrap()
}

/// `frame` with the JSON fields in `patch` replaced.
fn patched_spot_frame(frame: &KrakenWsExecutionData, patch: Value) -> KrakenWsExecutionData {
    let Value::Object(patch) = patch else {
        panic!("expected the patch as a JSON object");
    };

    let mut value = serde_json::to_value(frame).unwrap();
    for (key, field) in patch {
        value[key] = field;
    }

    spot_frame(value)
}

/// The engine's only order.
fn only_order(harness: &ExecutionHarness) -> OrderAny {
    let cache = harness.cache().borrow();
    let orders = cache.orders(None, None, None, None, None);
    assert_eq!(orders.len(), 1);
    orders[0].clone()
}

/// A tracked stop's amendment can omit the order type. An omitted trigger unit requires absolute
/// price evidence, which an unchanged static snapshot can restore without an update.
#[rstest]
#[case::static_unit(Some("static"), &[], "0.9125")]
#[case::omitted_unit(None, &[], "0.9125")]
#[case::relative_amend_unit_omitted(None, &[("amended", "pct", 5.0)], "0.9121")]
#[case::relative_snapshot_unit_omitted(None, &[("new", "pct", 5.0)], "0.9121")]
#[case::absolute_snapshot_restores_unit(
    None,
    &[("new", "pct", 5.0), ("new", "static", 0.9121)],
    "0.9125",
)]
fn test_spot_tracked_stop_amended_without_order_type_moves_its_trigger(
    #[case] stated_unit: Option<&str>,
    #[case] intervening_triggers: &[(&str, &str, f64)],
    #[case] expected_trigger: &str,
) {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let client_order_id = ClientOrderId::from("O-TRACKED-STOP");
    let quantity = Quantity::from("5.00000000");
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(Price::from("0.9132"))
        .trigger_price(Price::from("0.9121"))
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, test_account_id());

    {
        let mut cache = harness.cache().borrow_mut();
        cache
            .add_order(order, None, Some(*KRAKEN_CLIENT_ID), false)
            .unwrap();
        cache.update_order(&submitted).unwrap();
    }

    let state = WsDispatchState::new();
    state.register_identity(
        client_order_id,
        OrderIdentity {
            strategy_id: test_strategy_id(),
            instrument_id: instrument.id(),
            order_side: OrderSide::Buy,
            order_type: OrderType::StopLimit,
            quantity,
        },
    );

    let new = spot_frame(json!({
        "order_id": "OTRK01-STLMT-000001",
        "cl_ord_id": "O-TRACKED-STOP",
        "exec_type": "new",
        "order_status": "new",
        "symbol": "USDC/EUR",
        "order_qty": 5.0,
        "timestamp": "2026-01-01T00:00:01.000000Z",
    }));
    let venue_order_id = "OTRK01-STLMT-000001";
    let start = spot_frame(json!({
        "order_id": venue_order_id,
        "exec_type": "amended",
        "order_status": "new",
        "order_qty": 5.0,
        "triggers": {"reference": "last", "price": 0.9121, "price_type": "static"},
        "timestamp": "2026-01-01T00:00:01.000000Z",
    }));
    let mut events = dispatch_spot_frames(&[new, start], &state, &instrument);

    for &(exec_type, price_type, trigger_price) in intervening_triggers {
        let frame = spot_frame(json!({
            "order_id": venue_order_id,
            "exec_type": exec_type,
            "order_status": "new",
            "order_qty": 5.0,
            "triggers": {"reference": "last", "price": trigger_price, "price_type": price_type},
            "timestamp": "2026-01-01T00:00:01.100000Z",
        }));
        let trigger_events = dispatch_spot_frames(&[frame], &state, &instrument);

        if exec_type == "new" {
            assert!(trigger_events[0].is_empty());
        }

        events.extend(trigger_events);
    }

    let mut amended = json!({
        "order_id": "OTRK01-STLMT-000001",
        "exec_type": "amended",
        "order_status": "new",
        "order_qty": 10.0,
        "limit_price": 0.914,
        "triggers": {"reference": "last", "price": 0.9125},
        "timestamp": "2026-01-01T00:00:02.000000Z",
    });

    if let Some(stated_unit) = stated_unit {
        amended["triggers"]["price_type"] = json!(stated_unit);
    }

    events.extend(dispatch_spot_frames(
        &[spot_frame(amended)],
        &state,
        &instrument,
    ));
    replay_spot_events(&harness, events);

    let order = only_order(&harness);
    assert_eq!(
        (
            order.status(),
            order.quantity(),
            order.trigger_price(),
            order.price()
        ),
        (
            OrderStatus::Accepted,
            Quantity::from("10.00000000"),
            Some(Price::from(expected_trigger)),
            Some(Price::from("0.9140")),
        ),
    );

    let fills =
        [("TABS01-AAAAA-000001", 5.0), ("TABS02-AAAAA-000002", 10.0)].map(|(trade_id, cum_qty)| {
            spot_frame(json!({
                "order_id": venue_order_id,
                "exec_type": "trade",
                "order_status": "partially_filled",
                "exec_id": trade_id,
                "side": "buy",
                "last_qty": 5.0,
                "last_price": 0.914,
                "cum_qty": cum_qty,
                "timestamp": "2026-01-01T00:00:03.000000Z",
            }))
        });

    replay_spot_events(&harness, dispatch_spot_frames(&fills, &state, &instrument));

    let order = only_order(&harness);
    assert_eq!(
        (order.status(), order.filled_qty()),
        (OrderStatus::Filled, Quantity::from("10.00000000"))
    );
    assert_eq!(
        order.trade_ids(),
        [
            &TradeId::from("TABS01-AAAAA-000001"),
            &TradeId::from("TABS02-AAAAA-000002")
        ]
    );
}

/// A trade that states no cumulative quantity still counts toward the order's, so a later
/// amendment that states none moves the engine order's quantity and limit rather than reading as
/// a fill decrease.
#[rstest]
fn test_spot_external_amendment_after_trade_without_cumulative_moves_order_terms() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let captured = captured_spot_frames(CAPTURED_STOP_ORDER_ID);
    let mut frames = captured[..3].to_vec();
    frames.push(patched_spot_frame(
        &captured[3],
        json!({"last_qty": 2.0, "cost": 1.8244, "cum_qty": null, "cum_cost": null, "avg_price": null}),
    ));
    frames.push(spot_frame(json!({
        "order_id": CAPTURED_STOP_ORDER_ID,
        "exec_type": "amended",
        "order_status": "partially_filled",
        "order_qty": 8.0,
        "limit_price": 0.914,
        "timestamp": "2026-01-01T00:00:05.000000Z",
    })));

    replay_spot_events(
        &harness,
        dispatch_spot_frames(&frames, &WsDispatchState::new(), &instrument),
    );

    let order = only_order(&harness);
    assert_eq!(
        (
            order.status(),
            order.quantity(),
            order.price(),
            order.filled_qty(),
        ),
        (
            OrderStatus::PartiallyFilled,
            Quantity::from("8.00000000"),
            Some(Price::from("0.9140")),
            Quantity::from("2.00000000"),
        ),
    );
    assert_eq!(
        order.trade_ids(),
        vec![&TradeId::from("TCAP14-STLMT-000014")]
    );
}

/// The open-orders snapshot entry Kraken sends on resubscribe for a kept order another client grew
/// from 5 to 10 during a reconnect, with the fields of the captured entry.
fn grown_order_snapshot_entry() -> KrakenWsExecutionData {
    patched_spot_frame(
        &captured_snapshot_frames()[3],
        json!({
            "order_id": CAPTURED_STOP_ORDER_ID,
            "order_type": "stop-loss-limit",
            "order_qty": 10.0,
            "limit_price": 0.9132,
            "timestamp": "2026-01-01T00:00:09.000000Z",
        }),
    )
}

/// A kept order another client grows from 5 to 10 while the stream reconnects takes the grown
/// quantity from Kraken's open-orders snapshot, so a trade at cumulative 5 leaves 5 open and the
/// next trade fills them.
#[rstest]
fn test_spot_external_order_grown_during_reconnect_fills_past_kept_quantity() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let state = WsDispatchState::new();
    let captured = captured_spot_frames(CAPTURED_STOP_ORDER_ID);

    let trade = |exec_id: &str, cum_qty: Value, cum_cost: Value, timestamp: &str| {
        patched_spot_frame(
            &captured[3],
            json!({"exec_id": exec_id, "cum_qty": cum_qty, "cum_cost": cum_cost, "timestamp": timestamp}),
        )
    };

    let mut frames = captured[..3].to_vec();
    frames.push(grown_order_snapshot_entry());
    frames.push(trade(
        "TGAP01-AAAAA-000001",
        json!(5.0),
        json!(4.561),
        "2026-01-01T00:00:10.000000Z",
    ));

    replay_spot_events(&harness, dispatch_spot_frames(&frames, &state, &instrument));

    let order = only_order(&harness);
    assert_eq!(
        (order.status(), order.quantity(), order.leaves_qty()),
        (
            OrderStatus::PartiallyFilled,
            Quantity::from("10.00000000"),
            Quantity::from("5.00000000"),
        ),
    );

    let filled = patched_spot_frame(
        &captured[4],
        json!({"cum_qty": 10.0, "cum_cost": 9.122, "timestamp": "2026-01-01T00:00:12.000000Z"}),
    );
    replay_spot_events(
        &harness,
        dispatch_spot_frames(
            &[
                trade(
                    "TGAP02-AAAAA-000002",
                    json!(10.0),
                    json!(9.122),
                    "2026-01-01T00:00:11.000000Z",
                ),
                filled,
            ],
            &state,
            &instrument,
        ),
    );

    let order = only_order(&harness);
    assert_eq!(
        (order.status(), order.filled_qty()),
        (OrderStatus::Filled, Quantity::from("10.00000000")),
    );
    assert_eq!(
        order.trade_ids(),
        vec![
            &TradeId::from("TGAP01-AAAAA-000001"),
            &TradeId::from("TGAP02-AAAAA-000002"),
        ]
    );
}

/// A kept order whose amendment is lost while the stream reconnects takes the amended quantity
/// from Kraken's open-orders snapshot.
#[rstest]
fn test_spot_external_order_amended_during_reconnect_takes_snapshot_quantity() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let state = WsDispatchState::new();
    let captured = captured_snapshot_frames();

    let lost_amendment = [
        captured[0].clone(),
        captured[1].clone(),
        captured[3].clone(),
    ];

    replay_spot_events(
        &harness,
        dispatch_spot_frames(&lost_amendment, &state, &instrument),
    );

    let order = only_order(&harness);
    assert_eq!(
        (
            order.status(),
            order.quantity(),
            order.price(),
            order.filled_qty(),
        ),
        (
            OrderStatus::Accepted,
            Quantity::from("6.00000000"),
            Some(Price::from("0.4571")),
            Quantity::from("0.00000000"),
        ),
    );

    replay_spot_events(
        &harness,
        dispatch_spot_frames(&captured[4..], &state, &instrument),
    );

    let order = only_order(&harness);
    assert_eq!(
        (order.status(), order.quantity()),
        (OrderStatus::Canceled, Quantity::from("6.00000000")),
    );
}

/// Kraken's open-orders snapshot states no cumulative quantity, so a kept order it restates keeps
/// the fills made before the reconnect while taking the quantity grown during it.
#[rstest]
fn test_spot_external_order_snapshot_keeps_fills_made_before_reconnect() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let state = WsDispatchState::new();
    let captured = captured_snapshot_frames();
    let trade = patched_spot_frame(
        &captured_spot_frames(CAPTURED_STOP_ORDER_ID)[3],
        json!({
            "order_id": CAPTURED_LIMIT_ORDER_ID,
            "order_type": "limit",
            "exec_id": "TGAP03-AAAAA-000003",
            "last_qty": 2.0,
            "last_price": 0.4571,
            "cost": 0.9142,
            "cum_qty": 2.0,
            "cum_cost": 0.9142,
            "avg_price": 0.4571,
            "liquidity_ind": "m",
            "timestamp": "2026-01-01T00:00:01.500000Z",
        }),
    );
    let snapshot = patched_spot_frame(
        &captured[3],
        json!({"order_qty": 10.0, "order_status": "partially_filled", "cum_cost": 0.9142}),
    );
    let frames = [captured[0].clone(), captured[1].clone(), trade, snapshot];

    replay_spot_events(&harness, dispatch_spot_frames(&frames, &state, &instrument));

    let order = only_order(&harness);
    assert_eq!(
        (
            order.status(),
            order.quantity(),
            order.filled_qty(),
            order.leaves_qty(),
        ),
        (
            OrderStatus::PartiallyFilled,
            Quantity::from("10.00000000"),
            Quantity::from("2.00000000"),
            Quantity::from("8.00000000"),
        ),
    );
}

/// An order first seen in Kraken's open-orders snapshot, placed while the stream was down, takes
/// its shape from the snapshot entry, so a later frame stating only what changed keeps its terms.
#[rstest]
fn test_spot_external_order_first_seen_in_snapshot_keeps_its_terms() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let captured = captured_snapshot_frames();

    replay_spot_events(
        &harness,
        dispatch_spot_frames(&captured[3..], &WsDispatchState::new(), &instrument),
    );

    let order = only_order(&harness);
    assert_eq!(
        (order.status(), order.quantity(), order.price()),
        (
            OrderStatus::Canceled,
            Quantity::from("6.00000000"),
            Some(Price::from("0.4571")),
        ),
    );
}

/// The executions frames of a limit buy of 0.0002 BTC/USDT at 70000.0 placed outside the node.
fn external_btc_frame(fields: Value) -> String {
    let Value::Object(fields) = fields else {
        panic!("expected the fields as a JSON object");
    };

    let mut data = json!({
        "order_id": "OGAP01-AAAAA-000001",
        "symbol": "BTC/USDT",
        "side": "buy",
        "order_type": "limit",
        "timestamp": "2026-04-11T00:00:00.000000Z",
    });

    for (key, field) in fields {
        data[key] = field;
    }

    json!({"channel": "executions", "type": "update", "data": [data]}).to_string()
}

/// After the executions stream reconnects, the client resubscribes asking for a snapshot of the
/// open orders, so a kept order's trade carries the quantity the snapshot restates.
#[rstest]
#[tokio::test]
async fn test_spot_ws_reconnect_restates_kept_orders_from_snapshot() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    let is_report = |event: &ExecutionEvent| matches!(event, ExecutionEvent::Report(_));
    let push = |message: String| state.ws_message_tx.send(message).unwrap();

    push(external_btc_frame(json!({
        "exec_type": "pending_new",
        "order_status": "pending_new",
        "order_qty": 0.0002,
        "limit_price": 70000.0,
        "time_in_force": "GTC",
    })));
    recv_until(&mut rx, is_report).await;
    wait_for_executions_subscriptions(&state, 1).await;
    state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    wait_for_executions_subscriptions(&state, 2).await;

    let snapshot = {
        let mut message: Value = serde_json::from_str(&external_btc_frame(json!({
            "exec_type": "new",
            "order_status": "new",
            "order_qty": 0.0003,
            "cum_cost": 0.0,
            "limit_price": 70000.0,
            "time_in_force": "GTC",
            "amended": true,
        })))
        .unwrap();
        message["type"] = json!("snapshot");
        message.to_string()
    };

    push(snapshot);
    recv_until(&mut rx, is_report).await;
    push(external_btc_frame(json!({
        "exec_type": "trade",
        "exec_id": "TGAP01-AAAAA-000001",
        "order_status": "partially_filled",
        "last_qty": 0.0002,
        "last_price": 70000.0,
        "cum_qty": 0.0002,
        "avg_price": 70000.0,
        "liquidity_ind": "m",
        "timestamp": "2026-04-11T00:00:01.000000Z",
    })));
    let traded = recv_until(&mut rx, is_report).await;

    let subscriptions = state.ws_execution_subscriptions.lock().unwrap().clone();
    assert_eq!(
        subscriptions
            .iter()
            .map(|params| (params["snap_orders"].clone(), params["snap_trades"].clone()))
            .collect::<Vec<_>>(),
        vec![(json!(false), json!(false)), (json!(true), json!(false))],
    );

    let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = &traded else {
        panic!("expected the trade's status with its fill, received {traded:?}");
    };

    assert_eq!(
        (report.order_status, report.quantity, fills.len()),
        (
            OrderStatus::PartiallyFilled,
            Quantity::from("0.00030000"),
            1
        ),
    );
}

/// A shape kept before the client disconnects is dropped when it connects again: that
/// subscription restates no open order, so a later trade of the order reports alone.
#[rstest]
#[tokio::test]
async fn test_spot_connect_drops_order_shapes_kept_before() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    let is_report = |event: &ExecutionEvent| matches!(event, ExecutionEvent::Report(_));
    let push = |message: String| state.ws_message_tx.send(message).unwrap();

    push(external_btc_frame(json!({
        "exec_type": "pending_new",
        "order_status": "pending_new",
        "order_qty": 0.0002,
        "limit_price": 70000.0,
        "time_in_force": "GTC",
    })));
    recv_until(&mut rx, is_report).await;
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();
    wait_for_count(&state.ws_connection_count, 2).await;
    push(external_btc_frame(json!({
        "exec_type": "trade",
        "exec_id": "TGAP02-AAAAA-000002",
        "order_status": "partially_filled",
        "last_qty": 0.0001,
        "last_price": 70000.0,
        "cum_qty": 0.0001,
        "avg_price": 70000.0,
        "liquidity_ind": "m",
        "timestamp": "2026-04-11T00:00:01.000000Z",
    })));

    let traded = recv_until(&mut rx, is_report).await;
    assert!(
        matches!(&traded, ExecutionEvent::Report(ExecutionReport::Order(_))),
        "expected the trade's status alone, received {traded:?}"
    );
}

#[rstest]
fn test_spot_external_reconnect_leaves_missed_fill_for_rest() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let state = WsDispatchState::new();
    let captured = captured_snapshot_frames();
    let snapshot = patched_spot_frame(
        &captured[3],
        json!({"order_qty": 10.0, "order_status": "partially_filled", "cum_qty": 2.0}),
    );
    let trade = patched_spot_frame(
        &captured_spot_frames(CAPTURED_STOP_ORDER_ID)[3],
        json!({
            "order_id": CAPTURED_LIMIT_ORDER_ID,
            "order_type": "limit",
            "exec_id": "TGAP02-AAAAA-000002",
            "last_qty": 2.0,
            "last_price": 0.4571,
            "cum_qty": 4.0,
            "cum_cost": 1.8284,
            "avg_price": 0.4571,
            "timestamp": "2026-01-01T00:00:10.000000Z"
        }),
    );

    let frames = [
        captured[0].clone(),
        captured[1].clone(),
        snapshot,
        trade.clone(),
    ];

    replay_spot_events(&harness, dispatch_spot_frames(&frames, &state, &instrument));
    let before_rest = only_order(&harness);

    let missed = patched_spot_frame(
        &trade,
        json!({
            "exec_id": "TGAP01-AAAAA-000001",
            "cum_qty": 2.0,
            "cum_cost": 0.9142,
            "timestamp": "2026-01-01T00:00:03.000000Z"
        }),
    );
    let missed = parse_ws_fill_report(
        &missed,
        &instrument,
        test_account_id(),
        UnixNanos::default(),
    )
    .unwrap();
    harness
        .exec_engine()
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Fill(Box::new(missed)));

    let amend = spot_frame(json!({
        "order_id": CAPTURED_LIMIT_ORDER_ID,
        "exec_type": "amended",
        "order_status": "partially_filled",
        "order_qty": 12.0,
        "limit_price": 0.4572,
        "timestamp": "2026-01-01T00:00:11.000000Z",
    }));
    replay_spot_events(
        &harness,
        dispatch_spot_frames(&[amend], &state, &instrument),
    );
    let after_rest = only_order(&harness);

    assert_eq!(before_rest.filled_qty(), Quantity::from("2.00000000"));
    assert_eq!(
        before_rest.trade_ids(),
        vec![&TradeId::from("TGAP02-AAAAA-000002")]
    );
    assert_eq!(
        (
            after_rest.filled_qty(),
            after_rest.quantity(),
            after_rest.price()
        ),
        (
            Quantity::from("4.00000000"),
            Quantity::from("12.00000000"),
            Some(Price::from("0.4572"))
        )
    );
    assert_eq!(
        after_rest.trade_ids(),
        vec![
            &TradeId::from("TGAP02-AAAAA-000002"),
            &TradeId::from("TGAP01-AAAAA-000001")
        ]
    );
}

#[rstest]
#[case::missing_side("side")]
#[case::missing_exec_id("exec_id")]
fn test_spot_external_failed_trade_parse_can_retry(#[case] field: &str) {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let state = WsDispatchState::new();
    let captured = captured_spot_frames(CAPTURED_MARKET_ORDER_ID);
    let invalid = patched_spot_frame(&captured[2], json!({ (field): null }));
    let frames = [captured[0].clone(), captured[1].clone(), invalid];
    replay_spot_events(&harness, dispatch_spot_frames(&frames, &state, &instrument));
    let before_retry = only_order(&harness);

    replay_spot_events(
        &harness,
        dispatch_spot_frames(&captured[2..], &state, &instrument),
    );
    let after_retry = only_order(&harness);

    assert_eq!(before_retry.status(), OrderStatus::Accepted);
    assert_eq!(before_retry.filled_qty(), Quantity::from("0.00000000"));
    assert!(before_retry.trade_ids().is_empty());
    assert_eq!(after_retry.status(), OrderStatus::Filled);
    assert_eq!(after_retry.filled_qty(), Quantity::from("5.00000000"));
    assert_eq!(
        after_retry.trade_ids(),
        vec![&TradeId::from("TCAP15-MARKT-000015")]
    );
}

#[rstest]
fn test_spot_external_snapshot_preserves_iceberg_display_and_gtd_expiry() {
    let instrument = usdc_eur_pair();
    let harness = usdc_eur_harness();
    let captured = captured_snapshot_frames();
    let snapshot = patched_spot_frame(
        &captured[3],
        json!({
            "order_type": "iceberg",
            "time_in_force": "GTD",
            "expire_time": "2026-01-02T00:00:00Z",
            "post_only": true,
            "display_qty": 1.5,
        }),
    );
    let frames = [snapshot, captured[4].clone()];
    replay_spot_events(
        &harness,
        dispatch_spot_frames(&frames, &WsDispatchState::new(), &instrument),
    );
    let order = only_order(&harness);

    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.quantity(), Quantity::from("6.00000000"));
    assert_eq!(order.time_in_force(), TimeInForce::Gtd);
    assert_eq!(
        order.expire_time(),
        Some(UnixNanos::from(1_767_312_000_000_000_000_u64))
    );
    assert_eq!(order.display_qty(), Some(Quantity::from("1.50000000")));
    assert!(order.is_post_only());
}

/// A token request that fails after a reconnect does not end the executions stream: the client
/// repeats the request and subscribes on the same connection once Kraken issues a token.
#[rstest]
#[case::unavailable("EService:Unavailable")]
#[case::stale_nonce("EAPI:Invalid nonce")]
#[tokio::test]
async fn test_spot_ws_executions_resume_after_a_failed_token_request(#[case] error: &'static str) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    reconnect_with_token_errors(&state, &[error]).await;
    wait_for_executions_subscriptions(&state, 2).await;
    state
        .ws_message_tx
        .send(external_btc_frame(json!({
            "exec_type": "pending_new",
            "order_status": "pending_new",
            "order_qty": 0.0002,
            "limit_price": 70000.0,
            "time_in_force": "GTC",
        })))
        .unwrap();
    recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

    assert_eq!(state.ws_connection_count.load(Ordering::Relaxed), 2);
    assert_eq!(state.ws_token_request_count.load(Ordering::Relaxed), 3);
    assert_eq!(
        state.ws_execution_subscriptions.lock().unwrap()[1]["snap_orders"],
        json!(true),
    );
}

/// While the client repeats a failed token request, its feed keeps running and orders go over
/// REST. They return to the WebSocket with the token.
#[rstest]
#[tokio::test]
async fn test_spot_orders_use_rest_until_a_repeated_token_request_succeeds() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) =
        create_test_spot_execution_client_with(addr, |config| config.use_ws_trade = true);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    reconnect_with_token_errors(&state, &["EService:Unavailable"; 2]).await;
    // The first failure has cleared the token by the time the client repeats the request
    wait_for_count(&state.ws_token_request_count, 3).await;
    state
        .ws_message_tx
        .send(external_btc_frame(json!({
            "exec_type": "pending_new",
            "order_status": "pending_new",
            "order_qty": 0.0002,
            "limit_price": 70000.0,
            "time_in_force": "GTC",
        })))
        .unwrap();
    recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;
    assert_eq!(state.ws_execution_subscriptions.lock().unwrap().len(), 1);

    let order = add_spot_limit_order_to_cache(&cache, ClientOrderId::new("spot-token-001"));
    client.submit_order(submit_order_command(&order)).unwrap();
    wait_for_count(&state.submit_request_count, 1).await;
    assert!(state.ws_submit_requests.lock().unwrap().is_empty());

    wait_for_executions_subscriptions(&state, 2).await;
    let order = add_spot_limit_order_to_cache(&cache, ClientOrderId::new("spot-token-002"));
    client.submit_order(submit_order_command(&order)).unwrap();
    wait_until_async(
        || async { state.ws_submit_requests.lock().unwrap().len() == 1 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(state.submit_request_count.load(Ordering::Relaxed), 1);
}

/// The client does not repeat a request Kraken refused for its API key, which Kraken asks clients
/// not to retry, but asks once more on each new connection.
#[rstest]
#[case::key("EAPI:Invalid key")]
#[case::signature("EAPI:Invalid signature")]
#[tokio::test]
async fn test_spot_ws_refused_api_key_waits_for_the_next_reconnect(#[case] error: &'static str) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    reconnect_with_token_errors(&state, &[error]).await;
    tokio::time::sleep(TOKEN_RETRY_MARGIN).await;
    assert_eq!(state.ws_token_request_count.load(Ordering::Relaxed), 2);

    state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    wait_for_executions_subscriptions(&state, 2).await;
    assert_eq!(state.ws_token_request_count.load(Ordering::Relaxed), 3);
}

/// A connection lost while the client waits to repeat a token request, or while it repeats one,
/// leaves the subscribe to the replay on the next connection, so Kraken gets it once.
#[rstest]
#[case::waiting(false)]
#[case::requesting(true)]
#[tokio::test]
async fn test_spot_ws_reconnect_replaces_a_pending_token_request(#[case] requesting: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    reconnect_with_token_errors(&state, &["EService:Unavailable"]).await;
    let (release, released) = tokio::sync::oneshot::channel();

    if requesting {
        let message = WS_DROP.to_string();
        hold_response_for_message(&state, SPOT_WS_TOKEN_PATH, message, released).await;
    } else {
        state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    }

    wait_for_executions_subscriptions(&state, 2).await;
    let _ = release.send(());
    tokio::time::sleep(TOKEN_RETRY_MARGIN).await;

    assert_eq!(state.ws_connection_count.load(Ordering::Relaxed), 3);
    assert_eq!(state.ws_execution_subscriptions.lock().unwrap().len(), 2);
}

/// A connection lost during the first token request after a reconnect leaves the subscribe to the
/// replay on its replacement, so Kraken gets it once.
#[rstest]
#[tokio::test]
async fn test_spot_ws_reconnect_replaces_the_first_token_request() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();
    wait_for_executions_subscriptions(&state, 1).await;

    let (release, released) = tokio::sync::oneshot::channel();
    let message = WS_DROP.to_string();
    hold_response_for_message(&state, SPOT_WS_TOKEN_PATH, message, released).await;
    state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    wait_for_count(&state.ws_connection_count, 3).await;
    release.send(()).unwrap();
    wait_for_count(&state.ws_token_request_count, 3).await;
    tokio::time::sleep(TOKEN_RETRY_MARGIN).await;

    assert_eq!(state.ws_connection_count.load(Ordering::Relaxed), 3);
    assert_eq!(state.ws_token_request_count.load(Ordering::Relaxed), 3);
    assert_eq!(state.ws_execution_subscriptions.lock().unwrap().len(), 2);
}

/// A client stopped during a repeated token request does not subscribe with the token it gets.
#[rstest]
#[tokio::test]
async fn test_spot_ws_stop_during_a_repeated_token_request_sends_no_subscribe() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    reconnect_with_token_errors(&state, &["EService:Unavailable"]).await;
    let (release, released) = tokio::sync::oneshot::channel();
    let frame = external_btc_frame(json!({
        "exec_type": "pending_new",
        "order_status": "pending_new",
        "order_qty": 0.0002,
        "limit_price": 70000.0,
        "time_in_force": "GTC",
    }));

    // The server pushes the frame once the request arrives, so its report shows one in flight
    hold_response_for_message(&state, SPOT_WS_TOKEN_PATH, frame, released).await;
    recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;
    client.stop().unwrap();
    release.send(()).unwrap();
    wait_for_count(&state.ws_token_request_count, 3).await;
    tokio::time::sleep(TOKEN_RETRY_MARGIN).await;

    assert_eq!(state.ws_token_request_count.load(Ordering::Relaxed), 3);
    assert_eq!(state.ws_execution_subscriptions.lock().unwrap().len(), 1);
}

/// A stopped or disconnected client makes no further token request.
#[rstest]
#[case::stop(true)]
#[case::disconnect(false)]
#[tokio::test]
async fn test_spot_ws_shutdown_ends_a_pending_token_request(#[case] stop: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_spot_execution_client_with(addr, |_| {});
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    reconnect_with_token_errors(&state, &["EService:Unavailable"; 3]).await;

    if stop {
        client.stop().unwrap();
    } else {
        client.disconnect().await.unwrap();
    }

    tokio::time::sleep(TOKEN_RETRY_MARGIN).await;

    assert_eq!(state.ws_token_request_count.load(Ordering::Relaxed), 2);
    assert_eq!(state.ws_execution_subscriptions.lock().unwrap().len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_spot_ws_reconnect_preserves_snapshot_opt_out() {
    let (addr, state) = start_test_server().await.unwrap();
    let config = create_test_spot_exec_config(addr);

    let mut client = KrakenSpotWebSocketClient::new(
        KrakenDataClientConfig {
            api_key: Some(config.api_key.clone()),
            api_secret: Some(config.api_secret.clone()),
            base_url: config.base_url.clone(),
            ws_private_url: Some(config.ws_url()),
            ..Default::default()
        },
        CancellationToken::new(),
        None,
    )
    .unwrap();

    client.connect().await.unwrap();
    client.authenticate().await.unwrap();
    client.subscribe_executions(false, false).await.unwrap();

    wait_until_async(
        || async { state.ws_execution_subscriptions.lock().unwrap().len() == 1 },
        Duration::from_secs(5),
    )
    .await;
    state.ws_message_tx.send(WS_DROP.to_string()).unwrap();
    wait_until_async(
        || async { state.ws_execution_subscriptions.lock().unwrap().len() >= 2 },
        Duration::from_secs(5),
    )
    .await;
    client.close().await.unwrap();

    let subscriptions = state.ws_execution_subscriptions.lock().unwrap();
    assert_eq!(
        subscriptions
            .iter()
            .map(|params| (params["snap_orders"].clone(), params["snap_trades"].clone()))
            .collect::<Vec<_>>(),
        vec![(json!(false), json!(false)), (json!(false), json!(false))],
    );
}

fn spot_order_row_fixture(cl_ord_id: &str, status: &str, opentm: f64) -> Value {
    let mut row =
        serde_json::from_str::<Value>(include_str!("../../test_data/http_open_orders.json"))
            .unwrap()["result"]["open"]["O26VBY-ISGAE-JP5TLU"]
            .take();
    row["cl_ord_id"] = json!(cl_ord_id);
    row["opentm"] = json!(opentm);
    row["status"] = json!(status);
    row
}

fn spot_trade_row_fixture(ordertxid: &str, vol: &str, time: f64) -> Value {
    let mut trade =
        serde_json::from_str::<Value>(include_str!("../../test_data/http_trades_history.json"))
            .unwrap()["result"]["trades"]["TCCCTY-WJ6EO-4FP4VZ"]
            .take();
    let qty: Decimal = vol.parse().unwrap();
    trade["ordertxid"] = json!(ordertxid);
    trade["vol"] = json!(vol);
    trade["price"] = json!("29500.00");
    trade["cost"] = json!(format!("{:.2}", qty * dec!(29500)));
    trade["fee"] = json!("10.00");
    trade["time"] = json!(time);
    trade
}

async fn setup_ambiguous_spot_buy_submission() -> (
    TestServerState,
    ExecutionHarness,
    InstrumentAny,
    ClientOrderId,
    String,
    u64,
) {
    let (addr, state) = start_test_server().await.unwrap();
    state.command_responses.lock().await.submit = OrderCommandResponse::AmbiguousFailure;

    let instrument = btcusdt_spot_instrument();
    let mut harness = spot_harness(&instrument);
    connect_restarted_spot_client(&harness, addr, false).await;
    end_startup_read(&harness).await;

    let now = now_secs();
    let client_order_id = ClientOrderId::from(LONG_CLIENT_ORDER_ID);
    let echoed = truncate_cl_ord_id(&client_order_id);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.00000000"))
        .price(Price::from("29500.00"))
        .ts_init(UnixNanos::from(now * 1_000_000_000))
        .build();
    harness
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(*KRAKEN_CLIENT_ID), false)
        .unwrap();

    {
        let engine = harness.exec_engine().borrow();
        let client = engine.get_client(&KRAKEN_CLIENT_ID).unwrap();
        client.submit_order(submit_order_command(&order)).unwrap();
    }
    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.status() == OrderStatus::Submitted)
            })
            .await
    );
    wait_for_count(&state.submit_request_count, 1).await;

    (state, harness, instrument, client_order_id, echoed, now)
}

fn dispatch_spot_query_order(
    harness: &ExecutionHarness,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
) {
    let engine = harness.exec_engine().borrow();
    let client = engine.get_client(&KRAKEN_CLIENT_ID).unwrap();
    client
        .query_order(QueryOrder::new(
            test_trader_id(),
            Some(*KRAKEN_CLIENT_ID),
            test_strategy_id(),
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
}

/// A locally rejected order with no venue ID (as left by `ResolveLocally` after a submit timeout)
/// must not claim either an open or a filled Kraken row on the next startup: with `client_order_id`
/// left empty, the engine picks the Kraken row up as an external order instead of dropping it.
#[rstest]
#[case::open_row(false)]
#[case::filled_row(true)]
#[tokio::test]
async fn test_spot_startup_rejected_local_order_does_not_claim_kraken_row(#[case] is_filled: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument = btcusdt_spot_instrument();
    let harness = spot_harness(&instrument);
    let now = now_secs();
    let client_order_id = ClientOrderId::from(LONG_CLIENT_ORDER_ID);
    let echoed = truncate_cl_ord_id(&client_order_id);

    let rejected_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.50000000"))
        .price(Price::from("29500.00"))
        .ts_init(UnixNanos::from(now * 1_000_000_000))
        .build();
    {
        let mut cache = harness.cache().borrow_mut();
        cache
            .add_order(rejected_order.clone(), None, Some(*KRAKEN_CLIENT_ID), false)
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::submitted(
                &rejected_order,
                test_account_id(),
            ))
            .unwrap();
        let rejected = OrderRejected::new(
            test_trader_id(),
            test_strategy_id(),
            instrument.id(),
            client_order_id,
            test_account_id(),
            "In-flight order check exhausted".into(),
            UUID4::new(),
            UnixNanos::from(now * 1_000_000_000),
            UnixNanos::from(now * 1_000_000_000),
            true,
            false,
            None,
        );
        cache
            .update_order(&OrderEventAny::Rejected(rejected))
            .unwrap();
    }

    let venue_order_id = VenueOrderId::from(if is_filled {
        "OREJFL-AAAAA-000001"
    } else {
        "OREJOP-AAAAA-000001"
    });
    let trade_id = TradeId::from("TREJFL-AAAAA-000001");
    let mut row = spot_order_row_fixture(
        &echoed,
        if is_filled { "closed" } else { "open" },
        now as f64 + 1.0,
    );
    row["vol"] = json!("0.50000000");

    if is_filled {
        row["closetm"] = json!(now as f64 + 2.0);
        row["vol_exec"] = json!("0.50000000");
        row["price"] = json!("29500.00");
        row["cost"] = json!("14750.00");
        row["trades"] = json!([trade_id.as_str()]);

        let trade = spot_trade_row_fixture(venue_order_id.as_str(), "0.50000000", now as f64 + 1.5);

        *state.spot_open_orders_json.lock().await =
            Some(r#"{"error":[],"result":{"open":{}}}"#.to_string());
        *state.closed_orders_json.lock().await = Some(
            json!({"error": [], "result": {"closed": { venue_order_id.as_str(): row }, "count": 1}})
                .to_string(),
        );
        *state.trades_history_json.lock().await = Some(
            json!({"error": [], "result": {"trades": { trade_id.as_str(): trade }, "count": 1}})
                .to_string(),
        );
    } else {
        *state.spot_open_orders_json.lock().await = Some(
            json!({"error": [], "result": {"open": { venue_order_id.as_str(): row }}}).to_string(),
        );
    }

    connect_restarted_spot_client(&harness, addr, false).await;
    let mass_status = spot_mass_status(&harness, None).await;
    assert_eq!(
        mass_status.order_reports()[&venue_order_id].client_order_id,
        None,
        "a closed local order without a txid must not claim the Kraken row",
    );

    let mut manager = spot_manager(&harness, startup_manager_config(true, None));
    manager.reconcile_execution_mass_status(&mass_status, harness.exec_engine());

    let cache = harness.cache().borrow();
    let local = cache.order(&client_order_id).unwrap();
    assert_eq!(local.status(), OrderStatus::Rejected);
    assert!(local.filled_qty().is_zero());
    assert_eq!(local.venue_order_id(), None);

    let external_id = *cache
        .client_order_id(&venue_order_id)
        .expect("the engine must pick up the Kraken row as an external order");
    assert_ne!(external_id, client_order_id);
    let external = cache.order(&external_id).unwrap();
    assert!(external.strategy_id().is_external());

    if is_filled {
        assert_eq!(external.status(), OrderStatus::Filled);
        assert_eq!(external.filled_qty().as_decimal(), dec!(0.5));
        assert_eq!(external.trade_ids(), vec![&trade_id]);
        assert_eq!(signed_open_qty(&cache, instrument.id()), dec!(0.5));
    } else {
        assert_eq!(external.status(), OrderStatus::Accepted);
        assert!(external.filled_qty().is_zero());
    }
}

/// When `ClosedOrders` stops at its page cap, bulk and mass-status reads leave unindexed orders
/// without a `client_order_id` and single-order lookup defers, while txid-bound orders keep theirs.
#[rstest]
#[tokio::test]
async fn test_spot_page_cap_leaves_unindexed_client_order_id_empty_and_keeps_indexed() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_unthrottled_spot_execution_client(addr);
    add_test_spot_account_to_cache(&cache);
    client.connect().await.unwrap();

    let now = now_secs();
    let instrument_id = test_spot_instrument_id();
    let unindexed_id = ClientOrderId::from(LONG_CLIENT_ORDER_ID);
    let indexed_id = ClientOrderId::from(LONG_CLIENT_ORDER_ID_OTHER_DAY);
    let unindexed_txid = VenueOrderId::from("OCAPUN-AAAAA-000001");
    let indexed_txid = VenueOrderId::from("OCAPIN-AAAAA-000001");

    let add_buy = |id: ClientOrderId, txid: Option<VenueOrderId>| {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.50000000"))
            .price(Price::from("29500.00"))
            .ts_init(UnixNanos::from(now * 1_000_000_000))
            .build();
        let mut cache = cache.borrow_mut();
        cache
            .add_order(order.clone(), None, Some(*KRAKEN_CLIENT_ID), false)
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::submitted(&order, test_account_id()))
            .unwrap();

        if let Some(txid) = txid {
            cache
                .update_order(&TestOrderEventStubs::accepted(
                    &order,
                    test_account_id(),
                    txid,
                ))
                .unwrap();
        }
    };
    add_buy(unindexed_id, None);
    add_buy(indexed_id, Some(indexed_txid));

    *state.spot_open_orders_json.lock().await = Some(
        json!({
            "error": [],
            "result": {
                "open": {
                    unindexed_txid.as_str(): spot_order_row_fixture(&truncate_cl_ord_id(&unindexed_id), "open", now as f64 + 1.0),
                    indexed_txid.as_str(): spot_order_row_fixture(&truncate_cl_ord_id(&indexed_id), "open", now as f64 + 1.0),
                }
            }
        })
        .to_string(),
    );
    state.closed_orders_repeat.store(true, Ordering::Relaxed);
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTUSDT"]));

    let bulk_cmd = GenerateOrderStatusReports::new(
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
    let bulk = tokio::time::timeout(
        Duration::from_secs(120),
        client.generate_order_status_reports(&bulk_cmd),
    )
    .await
    .unwrap()
    .unwrap();
    let bulk_unindexed = bulk
        .iter()
        .find(|r| r.venue_order_id == unindexed_txid)
        .unwrap();
    let bulk_indexed = bulk
        .iter()
        .find(|r| r.venue_order_id == indexed_txid)
        .unwrap();
    assert_eq!(bulk_unindexed.client_order_id, None);
    assert_eq!(bulk_indexed.client_order_id, Some(indexed_id));

    let mass = tokio::time::timeout(Duration::from_secs(120), client.generate_mass_status(None))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!mass.reports_complete());
    assert_eq!(mass.order_reports()[&unindexed_txid].client_order_id, None);
    assert_eq!(
        mass.order_reports()[&indexed_txid].client_order_id,
        Some(indexed_id)
    );

    let single_cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        Some(unindexed_id),
        None,
        None,
        None,
        None,
    );
    let err = tokio::time::timeout(
        Duration::from_secs(120),
        client.generate_order_status_report(&single_cmd),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.to_string().contains("Incomplete"), "{err:#}");
    assert_eq!(
        state.closed_orders_request_count.load(Ordering::Relaxed),
        3 * SPOT_REPORT_PAGE_CAP,
    );
}

#[derive(Clone, Copy, Debug)]
enum QueryOrderFillSource {
    QueryTradesSingle,
    QueryTradesMulti,
    QueryTradesFullyFilled,
    TradesHistoryFallback,
}

/// A closed order with fills found by `query_order` applies its real venue fills rather than an
/// inferred fill, so a delayed stream fill (or replayed fill report) for the same trade does not
/// double-count the order's filled quantity or position.
#[rstest]
#[case::query_trades_single(QueryOrderFillSource::QueryTradesSingle)]
#[case::query_trades_multi(QueryOrderFillSource::QueryTradesMulti)]
#[case::query_trades_fully_filled(QueryOrderFillSource::QueryTradesFullyFilled)]
#[case::trades_history_fallback(QueryOrderFillSource::TradesHistoryFallback)]
#[tokio::test]
async fn test_spot_query_order_closed_partial_fill_deduplicates_delayed_stream_fill(
    #[case] source: QueryOrderFillSource,
) {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;

    let venue_order_id = VenueOrderId::from("OPARTC-AAAAA-000001");
    let (expected_status, kraken_status, expected_filled, trade_specs): (
        OrderStatus,
        &str,
        Decimal,
        Vec<(&str, &str, f64)>,
    ) = match source {
        QueryOrderFillSource::QueryTradesMulti => (
            OrderStatus::Canceled,
            "canceled",
            dec!(4.0),
            vec![
                ("TPART1-AAAAA-000001", "1.50000000", now as f64 + 1.0),
                ("TPART2-AAAAA-000002", "2.50000000", now as f64 + 1.5),
            ],
        ),
        QueryOrderFillSource::QueryTradesFullyFilled => (
            OrderStatus::Filled,
            "closed",
            dec!(10.0),
            vec![("TFULL1-AAAAA-000001", "10.00000000", now as f64 + 1.0)],
        ),
        QueryOrderFillSource::QueryTradesSingle | QueryOrderFillSource::TradesHistoryFallback => (
            OrderStatus::Canceled,
            "canceled",
            dec!(4.0),
            vec![("TPART1-AAAAA-000001", "4.00000000", now as f64 + 1.0)],
        ),
    };

    let mut closed_row = spot_order_row_fixture(&echoed, kraken_status, now as f64 + 0.5);
    closed_row["closetm"] = json!(now as f64 + 2.0);
    closed_row["vol"] = json!("10.00000000");
    closed_row["vol_exec"] = json!(format!("{expected_filled:.8}"));
    closed_row["price"] = json!("29500.00");
    closed_row["cost"] = json!(format!("{:.2}", expected_filled * dec!(29500)));

    if !matches!(source, QueryOrderFillSource::TradesHistoryFallback) {
        let ids: Vec<&str> = trade_specs.iter().map(|(id, _, _)| *id).collect();
        closed_row["trades"] = json!(ids);
    }

    let mut trades_map = serde_json::Map::new();

    for &(tid, vol, time) in &trade_specs {
        trades_map.insert(
            tid.to_string(),
            spot_trade_row_fixture(venue_order_id.as_str(), vol, time),
        );
    }

    *state.spot_open_orders_json.lock().await =
        Some(r#"{"error":[],"result":{"open":{}}}"#.to_string());
    *state.closed_orders_json.lock().await = Some(
        json!({"error": [], "result": {"closed": { venue_order_id.as_str(): closed_row }, "count": 1}})
            .to_string(),
    );

    match source {
        QueryOrderFillSource::TradesHistoryFallback => {
            *state.trades_history_json.lock().await = Some(
                json!({"error": [], "result": {"trades": trades_map, "count": trade_specs.len()}})
                    .to_string(),
            );
        }
        QueryOrderFillSource::QueryTradesSingle
        | QueryOrderFillSource::QueryTradesMulti
        | QueryOrderFillSource::QueryTradesFullyFilled => {
            *state.query_trades_json.lock().await =
                Some(json!({"error": [], "result": trades_map}).to_string());
        }
    }

    let trades_history_before = state.trades_history_request_count.load(Ordering::Relaxed);
    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.status() == expected_status)
            })
            .await,
        "queried closed order should reconcile to {expected_status:?}",
    );

    let expected_trade_ids: Vec<TradeId> = trade_specs
        .iter()
        .map(|(id, _, _)| TradeId::from(*id))
        .collect();
    {
        let cache = harness.cache().borrow();
        let reconciled = cache.order(&client_order_id).unwrap();
        assert_eq!(reconciled.status(), expected_status);
        assert_eq!(reconciled.filled_qty().as_decimal(), expected_filled);
        assert_eq!(reconciled.venue_order_id(), Some(venue_order_id));
        assert_eq!(
            reconciled.trade_ids(),
            expected_trade_ids.iter().collect::<Vec<_>>()
        );
        assert_eq!(signed_open_qty(&cache, instrument.id()), expected_filled);
    }

    // Delayed WebSocket frames for the same trade(s) and terminal status arrive after `query_order`
    let mut cum_qty = 0.0_f64;

    for (idx, &(tid, vol, _)) in trade_specs.iter().enumerate() {
        let last_qty: f64 = vol.parse().unwrap();
        cum_qty += last_qty;
        let ws_order_status = if expected_status == OrderStatus::Filled && cum_qty >= 10.0 {
            "filled"
        } else {
            "partially_filled"
        };
        let ws_trade = external_btc_frame(json!({
            "order_id": venue_order_id.as_str(),
            "cl_ord_id": echoed,
            "exec_type": "trade",
            "exec_id": tid,
            "order_status": ws_order_status,
            "order_qty": 10.0,
            "limit_price": 29500.0,
            "last_qty": last_qty,
            "last_price": 29500.0,
            "cum_qty": cum_qty,
            "cum_cost": cum_qty * 29500.0,
            "avg_price": 29500.0,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 10.0}],
            "timestamp": format!("2026-04-11T00:00:0{}.000000Z", idx + 1),
        }));
        state.ws_message_tx.send(ws_trade).unwrap();
    }

    if expected_status == OrderStatus::Canceled {
        let ws_cancel = external_btc_frame(json!({
            "order_id": venue_order_id.as_str(),
            "cl_ord_id": echoed,
            "exec_type": "canceled",
            "order_status": "canceled",
            "order_qty": 10.0,
            "cum_qty": cum_qty,
            "timestamp": "2026-04-11T00:00:09.000000Z",
        }));
        state.ws_message_tx.send(ws_cancel).unwrap();
    }

    // Push a trailing external-order sentinel so the WS consumer drains all delayed frames first
    state
        .ws_message_tx
        .send(external_btc_frame(json!({
            "order_id": "O-SENTINEL-DEDUP",
            "exec_type": "new",
            "order_status": "new",
            "side": "buy",
            "order_qty": 1.0,
            "limit_price": 29500.0,
            "timestamp": "2026-04-11T00:00:10.000000Z",
        })))
        .unwrap();
    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .client_order_id(&VenueOrderId::from("O-SENTINEL-DEDUP"))
                    .is_some()
            })
            .await,
        "WS consumer should process all delayed frames before assertions",
    );

    // Also deliver the same fills directly to the engine (independent of WS trade cache dedup)
    for &(tid, vol, _) in &trade_specs {
        let direct_fill = FillReport::new(
            test_account_id(),
            instrument.id(),
            venue_order_id,
            TradeId::from(tid),
            OrderSide::Buy,
            Quantity::from(vol),
            Price::from("29500.00"),
            Money::from("10.00 USDT"),
            LiquiditySide::Maker,
            Some(client_order_id),
            None,
            UnixNanos::from((now + 1) * 1_000_000_000),
            UnixNanos::from((now + 1) * 1_000_000_000),
            None,
        );
        harness
            .exec_engine()
            .borrow_mut()
            .reconcile_execution_report(&ExecutionReport::Fill(Box::new(direct_fill)));
    }

    let cache = harness.cache().borrow();
    let final_order = cache.order(&client_order_id).unwrap();
    assert_eq!(final_order.status(), expected_status);
    assert_eq!(
        final_order.filled_qty().as_decimal(),
        expected_filled,
        "delayed stream fill must be recognized as the same trade, not double-counted",
    );
    assert_eq!(
        final_order.trade_ids(),
        expected_trade_ids.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        signed_open_qty(&cache, instrument.id()),
        expected_filled,
        "position must match actual fills without double-counting",
    );

    if matches!(source, QueryOrderFillSource::TradesHistoryFallback) {
        assert_eq!(state.query_trades_request_count.load(Ordering::Relaxed), 0);
        assert!(state.trades_history_request_count.load(Ordering::Relaxed) > trades_history_before);
    } else {
        assert_eq!(state.query_trades_request_count.load(Ordering::Relaxed), 1);
    }
}

/// If the executions stream closes the local order while `query_order` is awaiting its fill read
/// (including via a close frame that reports a fill gap), `query_order` skips re-emitting on top of
/// the already-closed order so filled quantity and position are not double-counted.
#[rstest]
#[tokio::test]
async fn test_spot_query_order_skips_duplicate_emission_when_stream_closes_during_fill_lookup() {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;

    let venue_order_id = VenueOrderId::from("ORACE1-AAAAA-000001");
    let mut closed_row = spot_order_row_fixture(&echoed, "canceled", now as f64 + 0.5);
    closed_row["closetm"] = json!(now as f64 + 2.0);
    closed_row["vol"] = json!("10.00000000");
    closed_row["vol_exec"] = json!("4.00000000");
    closed_row["price"] = json!("29500.00");
    closed_row["cost"] = json!("118000.00");
    closed_row["trades"] = json!(["TRACE1-AAAAA-000001"]);

    let trade = spot_trade_row_fixture(venue_order_id.as_str(), "4.00000000", now as f64 + 1.0);

    *state.spot_open_orders_json.lock().await =
        Some(r#"{"error":[],"result":{"open":{}}}"#.to_string());
    *state.closed_orders_json.lock().await = Some(
        json!({"error": [], "result": {"closed": { venue_order_id.as_str(): closed_row }, "count": 1}})
            .to_string(),
    );
    *state.query_trades_json.lock().await =
        Some(json!({"error": [], "result": {"TRACE1-AAAAA-000001": trade}}).to_string());

    // Push a stream cancel with cum_qty=4.0 (no trade frame) as soon as QueryTrades arrives,
    // and hold the QueryTrades response until the stream close finishes reconciling.
    let ws_cancel_gap = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "cl_ord_id": echoed,
        "exec_type": "canceled",
        "order_status": "canceled",
        "order_qty": 10.0,
        "limit_price": 29500.0,
        "cum_qty": 4.0,
        "avg_price": 29500.0,
        "timestamp": "2026-04-11T00:00:02.000000Z",
    }));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    hold_response_for_message(&state, "/0/private/QueryTrades", ws_cancel_gap, release_rx).await;

    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.status() == OrderStatus::Canceled)
            })
            .await,
        "stream close should reconcile before QueryTrades is released",
    );

    release_tx.send(()).unwrap();
    wait_for_count(&state.query_trades_request_count, 1).await;
    state
        .ws_message_tx
        .send(external_btc_frame(json!({
            "order_id": "O-SENTINEL-RACE",
            "exec_type": "new",
            "order_status": "new",
            "side": "buy",
            "order_qty": 1.0,
            "limit_price": 29500.0,
            "timestamp": "2026-04-11T00:00:03.000000Z",
        })))
        .unwrap();
    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .client_order_id(&VenueOrderId::from("O-SENTINEL-RACE"))
                    .is_some()
            })
            .await,
    );
    harness.pump_for(Duration::from_millis(200)).await;

    let cache = harness.cache().borrow();
    let final_order = cache.order(&client_order_id).unwrap();
    assert_eq!(final_order.status(), OrderStatus::Canceled);
    assert_eq!(
        final_order.filled_qty().as_decimal(),
        dec!(4.0),
        "query_order must not apply a second fill on top of a stream-closed order",
    );
    assert_eq!(
        signed_open_qty(&cache, instrument.id()),
        dec!(4.0),
        "position must stay at 4, not double to 8",
    );
}

/// When `query_order` recovers an open Spot order without a venue order ID, it binds the venue
/// order ID in WebSocket dispatch state and clears the pending submission so a sparse `canceled`
/// frame (carrying only `order_id`, whether arriving before or after the query) closes the order
/// and another submission sharing the shortened `cl_ord_id` is not treated as ambiguous.
#[rstest]
#[case::sparse_cancel_after_query(false)]
#[case::sparse_cancel_before_query(true)]
#[tokio::test]
async fn test_spot_query_order_open_recovery_handles_sparse_cancel_and_clears_pending_submission(
    #[case] sparse_cancel_before_query: bool,
) {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;

    let venue_order_id = VenueOrderId::from("OOPEN1-AAAAA-000001");
    let mut open_row = spot_order_row_fixture(&echoed, "open", now as f64 + 0.5);
    open_row["vol"] = json!("10.00000000");

    *state.spot_open_orders_json.lock().await = Some(
        json!({"error": [], "result": {"open": { venue_order_id.as_str(): open_row }}}).to_string(),
    );
    *state.closed_orders_json.lock().await =
        Some(r#"{"error":[],"result":{"closed":{},"count":0}}"#.to_string());

    let sparse_cancel = spot_sparse_order_frame(4, venue_order_id.as_str());

    if sparse_cancel_before_query {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        hold_response_for_message(
            &state,
            SPOT_OPEN_ORDERS_PATH,
            with_external_order_frame(&sparse_cancel),
            release_rx,
        )
        .await;

        dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

        assert!(
            harness
                .pump_until(Duration::from_secs(5), |cache| {
                    cache
                        .client_order_id(&VenueOrderId::from("O-EXTERNAL"))
                        .is_some()
                })
                .await,
            "sparse cancel frame should be received and deferred before OpenOrders completes",
        );

        release_tx.send(()).unwrap();

        assert!(
            harness
                .pump_until(Duration::from_secs(5), |cache| {
                    cache
                        .order(&client_order_id)
                        .is_some_and(|o| o.status() == OrderStatus::Canceled)
                })
                .await,
            "deferred sparse cancel should replay and cancel the order once query_order binds it",
        );

        let cache = harness.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
        assert_eq!(
            order
                .events()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
                .count(),
            1,
        );
        return;
    }

    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::Accepted
                        && o.venue_order_id() == Some(venue_order_id)
                })
            })
            .await,
        "query_order should recover the open order and attach its venue order ID",
    );

    // Submit a second order sharing the same shortened cl_ord_id to prove the first order left
    // `pending_submissions` and no longer makes later echoes ambiguous.
    let second_id = ClientOrderId::from(echoed.as_str());
    assert_ne!(second_id, client_order_id);
    assert_eq!(truncate_cl_ord_id(&second_id), echoed);
    let second_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(second_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.00000000"))
        .price(Price::from("30500.00"))
        .ts_init(UnixNanos::from((now + 2) * 1_000_000_000))
        .build();
    harness
        .cache()
        .borrow_mut()
        .add_order(second_order.clone(), None, Some(*KRAKEN_CLIENT_ID), false)
        .unwrap();
    {
        let engine = harness.exec_engine().borrow();
        let client = engine.get_client(&KRAKEN_CLIENT_ID).unwrap();
        client
            .submit_order(submit_order_command(&second_order))
            .unwrap();
    }
    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&second_id)
                    .is_some_and(|o| o.status() == OrderStatus::Submitted)
            })
            .await,
    );
    wait_for_count(&state.submit_request_count, 2).await;

    let second_venue_id = VenueOrderId::from("OOPEN2-AAAAA-000002");
    let second_ws_new = external_btc_frame(json!({
        "order_id": second_venue_id.as_str(),
        "cl_ord_id": echoed,
        "exec_type": "new",
        "order_status": "new",
        "side": "sell",
        "order_qty": 1.0,
        "limit_price": 30500.0,
        "timestamp": "2026-04-11T00:00:03.000000Z",
    }));
    state.ws_message_tx.send(second_ws_new).unwrap();
    state.ws_message_tx.send(sparse_cancel).unwrap();

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.status() == OrderStatus::Canceled)
                    && cache.order(&second_id).is_some_and(|o| {
                        o.status() == OrderStatus::Accepted
                            && o.venue_order_id() == Some(second_venue_id)
                    })
            })
            .await,
        "follow-up sparse cancel must close the recovered order and the second submission must accept cleanly",
    );

    let cache = harness.cache().borrow();
    let first = cache.order(&client_order_id).unwrap();
    assert_eq!(first.status(), OrderStatus::Canceled);
    assert_eq!(first.venue_order_id(), Some(venue_order_id));
    assert_eq!(
        first
            .events()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
            .count(),
        1,
    );
}

/// When `query_order` recovers an open Spot order that already has partial fills (`vol_exec > 0`),
/// it fetches the real trades via `QueryTrades`, emits `OrderWithFills` (avoiding a duplicate
/// `OrderAccepted`), deduplicates a delayed stream replay of that fill, and closes cleanly when
/// the remaining quantity fills on the stream.
#[tokio::test]
async fn test_spot_query_order_open_partial_fill_fetches_trades_and_closes_on_remaining_ws_fill() {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;

    let venue_order_id = VenueOrderId::from("OOPENP-AAAAA-000001");
    let mut open_row = spot_order_row_fixture(&echoed, "open", now as f64 + 0.5);
    open_row["vol"] = json!("10.00000000");
    open_row["vol_exec"] = json!("4.00000000");
    open_row["cost"] = json!("118000.00000");
    open_row["fee"] = json!("10.00000");
    open_row["price"] = json!("29500.00000");
    open_row["trades"] = json!(["TOPEN1-AAAAA-000001"]);

    let trade = spot_trade_row_fixture(venue_order_id.as_str(), "4.00000000", now as f64 + 1.0);

    *state.spot_open_orders_json.lock().await = Some(
        json!({"error": [], "result": {"open": { venue_order_id.as_str(): open_row }}}).to_string(),
    );
    *state.closed_orders_json.lock().await =
        Some(r#"{"error":[],"result":{"closed":{},"count":0}}"#.to_string());
    *state.query_trades_json.lock().await =
        Some(json!({"error": [], "result": {"TOPEN1-AAAAA-000001": trade}}).to_string());

    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::PartiallyFilled
                        && o.filled_qty().as_decimal() == dec!(4.0)
                })
            })
            .await,
        "query_order should recover the open partial fill with its real trade",
    );

    let delayed_dup = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "cl_ord_id": echoed,
        "exec_type": "trade",
        "exec_id": "TOPEN1-AAAAA-000001",
        "order_status": "partially_filled",
        "order_qty": 10.0,
        "limit_price": 29500.0,
        "last_qty": 4.0,
        "last_price": 29500.0,
        "cum_qty": 4.0,
        "cum_cost": 118_000.0,
        "avg_price": 29500.0,
        "liquidity_ind": "m",
        "fees": [{"asset": "USDT", "qty": 10.0}],
        "timestamp": "2026-04-11T00:00:02.000000Z",
    }));
    let remaining_fill = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "cl_ord_id": echoed,
        "exec_type": "trade",
        "exec_id": "TOPEN2-AAAAA-000002",
        "order_status": "filled",
        "order_qty": 10.0,
        "limit_price": 29500.0,
        "last_qty": 6.0,
        "last_price": 29500.0,
        "cum_qty": 10.0,
        "cum_cost": 295_000.0,
        "avg_price": 29500.0,
        "liquidity_ind": "m",
        "fees": [{"asset": "USDT", "qty": 15.0}],
        "timestamp": "2026-04-11T00:00:03.000000Z",
    }));
    state.ws_message_tx.send(delayed_dup).unwrap();
    state.ws_message_tx.send(remaining_fill).unwrap();

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.status() == OrderStatus::Filled)
            })
            .await,
        "remaining stream fill should close the order cleanly without duplicating the first trade",
    );

    let cache = harness.cache().borrow();
    let final_order = cache.order(&client_order_id).unwrap();
    assert_eq!(final_order.status(), OrderStatus::Filled);
    assert_eq!(final_order.filled_qty().as_decimal(), dec!(10.0));
    assert_eq!(
        final_order
            .events()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
            .count(),
        1,
    );
    assert_eq!(
        final_order
            .events()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        2,
    );
    assert_eq!(signed_open_qty(&cache, instrument.id()), dec!(10.0));
}

/// If a pending order binds to its real venue order ID on the WebSocket stream while `query_order`
/// (without a venue order ID) is awaiting REST, an older canceled order sharing the shortened
/// `cl_ord_id` within the 5-second match window must not be emitted under the live order's ID.
#[tokio::test]
async fn test_spot_query_order_inferred_closed_match_does_not_cancel_order_bound_during_read() {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;

    let real_venue_id = VenueOrderId::from("OREAL1-AAAAA-000001");
    let old_venue_id = VenueOrderId::from("OOLD01-AAAAA-000001");

    let mut old_closed_row = spot_order_row_fixture(&echoed, "canceled", (now - 1) as f64);
    old_closed_row["closetm"] = json!(now as f64);
    old_closed_row["vol"] = json!("10.00000000");
    old_closed_row["vol_exec"] = json!("0.00000000");

    *state.spot_open_orders_json.lock().await =
        Some(r#"{"error":[],"result":{"open":{}}}"#.to_string());
    *state.closed_orders_json.lock().await = Some(
        json!({"error": [], "result": {"closed": { old_venue_id.as_str(): old_closed_row }, "count": 1}})
            .to_string(),
    );

    // Hold ClosedOrders while WS binds the live order to real_venue_id
    let ws_live_new = external_btc_frame(json!({
        "order_id": real_venue_id.as_str(),
        "cl_ord_id": echoed,
        "exec_type": "new",
        "order_status": "new",
        "side": "buy",
        "order_qty": 10.0,
        "limit_price": 29500.0,
        "timestamp": "2026-04-11T00:00:01.000000Z",
    }));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    hold_response_for_message(&state, "/0/private/ClosedOrders", ws_live_new, release_rx).await;

    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::Accepted && o.venue_order_id() == Some(real_venue_id)
                })
            })
            .await,
        "live order should bind to its real venue order ID before ClosedOrders completes",
    );

    release_tx.send(()).unwrap();
    harness.pump_for(Duration::from_millis(200)).await;

    let cache = harness.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(
        order.status(),
        OrderStatus::Accepted,
        "older canceled order sharing shortened cl_ord_id must not cancel the live order",
    );
    assert_eq!(order.venue_order_id(), Some(real_venue_id));
}

/// If a WebSocket `amended` frame raises quantity on an already-bound open order while `query_order`
/// is awaiting a stale `OpenOrders` snapshot, dispatch must keep the amended quantity so a partial
/// fill at the old quantity does not retire dispatch early and suppress a follow-up sparse cancel.
#[tokio::test]
async fn test_spot_query_order_keeps_ws_amended_quantity_when_already_bound() {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;

    let venue_order_id = VenueOrderId::from("OAMND1-AAAAA-000001");
    let ws_new = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "cl_ord_id": echoed,
        "exec_type": "new",
        "order_status": "new",
        "side": "buy",
        "order_qty": 10.0,
        "limit_price": 29500.0,
        "timestamp": "2026-04-11T00:00:01.000000Z",
    }));
    state.ws_message_tx.send(ws_new).unwrap();

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::Accepted
                        && o.venue_order_id() == Some(venue_order_id)
                })
            })
            .await,
    );

    // Stale OpenOrders still reports pre-amend qty=10.0
    let mut stale_open_row = spot_order_row_fixture(&echoed, "open", now as f64 + 0.5);
    stale_open_row["vol"] = json!("10.00000000");
    *state.spot_open_orders_json.lock().await = Some(
        json!({"error": [], "result": {"open": { venue_order_id.as_str(): stale_open_row }}})
            .to_string(),
    );

    // Hold OpenOrders while WS delivers amended qty=20.0 followed by a partial fill of 2.0
    let ws_amended = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "exec_type": "amended",
        "order_status": "new",
        "side": "buy",
        "order_qty": 20.0,
        "limit_price": 29600.0,
        "timestamp": "2026-04-11T00:00:02.000000Z",
    }));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    hold_response_for_message(&state, SPOT_OPEN_ORDERS_PATH, ws_amended, release_rx).await;

    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.quantity().as_decimal() == dec!(20.0))
            })
            .await,
        "WS amended frame should raise cached quantity to 20 before OpenOrders returns",
    );

    let ws_first_partial = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "exec_type": "trade",
        "exec_id": "TAMND0-AAAAA-000001",
        "order_status": "partially_filled",
        "side": "buy",
        "order_qty": 20.0,
        "limit_price": 29600.0,
        "last_qty": 2.0,
        "last_price": 29600.0,
        "cum_qty": 2.0,
        "cum_cost": 59_200.0,
        "avg_price": 29600.0,
        "liquidity_ind": "m",
        "fees": [{"asset": "USDT", "qty": 2.0}],
        "timestamp": "2026-04-11T00:00:02.500000Z",
    }));
    state.ws_message_tx.send(ws_first_partial).unwrap();
    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache
                    .order(&client_order_id)
                    .is_some_and(|o| o.filled_qty().as_decimal() == dec!(2.0))
            })
            .await,
    );

    release_tx.send(()).unwrap();
    harness.pump_for(Duration::from_millis(200)).await;

    // A second fill bringing cumulative filled to 10.0 (old quantity) must leave the 20.0 order
    // open in dispatch so a follow-up sparse cancel closes the remaining 10.0
    let ws_partial = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "exec_type": "trade",
        "exec_id": "TAMND1-AAAAA-000001",
        "order_status": "partially_filled",
        "side": "buy",
        "order_qty": 20.0,
        "limit_price": 29600.0,
        "last_qty": 8.0,
        "last_price": 29600.0,
        "cum_qty": 10.0,
        "cum_cost": 296_000.0,
        "avg_price": 29600.0,
        "liquidity_ind": "m",
        "fees": [{"asset": "USDT", "qty": 8.0}],
        "timestamp": "2026-04-11T00:00:03.000000Z",
    }));
    state.ws_message_tx.send(ws_partial).unwrap();
    state
        .ws_message_tx
        .send(spot_sparse_order_frame(4, venue_order_id.as_str()))
        .unwrap();

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::Canceled && o.filled_qty().as_decimal() == dec!(10.0)
                })
            })
            .await,
        "follow-up sparse cancel must close the remaining 10.0 instead of being dropped",
    );
}

#[tokio::test]
async fn test_spot_query_order_pending_status_accepts_and_applies_followup_ws_amend_and_cancel() {
    let (state, mut harness, instrument, client_order_id, echoed, now) =
        setup_ambiguous_spot_buy_submission().await;
    let venue_order_id = VenueOrderId::from("OPEND0-AAAAA-000001");

    // Kraken OpenOrders returns "status": "pending" -> OrderStatus::Initialized
    let mut pending_row = spot_order_row_fixture(&echoed, "pending", now as f64 + 0.5);
    pending_row["vol"] = json!("10.00000000");
    *state.spot_open_orders_json.lock().await = Some(
        json!({"error": [], "result": {"open": { venue_order_id.as_str(): pending_row }}})
            .to_string(),
    );
    *state.closed_orders_json.lock().await =
        Some(r#"{"error":[],"result":{"closed":{},"count":0}}"#.to_string());

    dispatch_spot_query_order(&harness, instrument.id(), client_order_id);

    // ExecutionEngine transitions Submitted -> Accepted on the Initialized report
    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::Accepted
                        && o.venue_order_id() == Some(venue_order_id)
                })
            })
            .await,
        "query_order returning Kraken pending status should accept the submitted order",
    );

    // Follow-up WS amended frame must emit OrderUpdated (not be dropped as unaccepted) and sparse
    // cancel must close cleanly without duplicate OrderAccepted transitions.
    let ws_amended = external_btc_frame(json!({
        "order_id": venue_order_id.as_str(),
        "exec_type": "amended",
        "order_status": "new",
        "side": "buy",
        "order_qty": 15.0,
        "limit_price": 29600.0,
        "timestamp": "2026-04-11T00:00:02.000000Z",
    }));
    state.ws_message_tx.send(ws_amended).unwrap();

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.quantity().as_decimal() == dec!(15.0)
                        && o.price().is_some_and(|p| p.as_decimal() == dec!(29600.0))
                })
            })
            .await,
        "WS amend after queried pending report should apply OrderUpdated",
    );

    state
        .ws_message_tx
        .send(spot_sparse_order_frame(4, venue_order_id.as_str()))
        .unwrap();

    assert!(
        harness
            .pump_until(Duration::from_secs(5), |cache| {
                cache.order(&client_order_id).is_some_and(|o| {
                    o.status() == OrderStatus::Canceled
                        && o.quantity().as_decimal() == dec!(15.0)
                        && o.price().is_some_and(|p| p.as_decimal() == dec!(29600.0))
                })
            })
            .await,
        "sparse WS cancel after queried pending report should cancel cleanly",
    );

    let cache = harness.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    let accepted_count = order
        .events()
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
        .count();
    assert_eq!(
        accepted_count, 1,
        "must not emit duplicate OrderAccepted after queried pending report",
    );
}
