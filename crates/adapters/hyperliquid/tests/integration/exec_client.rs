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

//! Integration tests for Hyperliquid execution client trading flows.
//!
//! These tests focus on order submission, cancellation, and modification flows
//! using mock HTTP and WebSocket servers. WebSocket execution parsing is tested in websocket.rs.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    future::{Future, poll_fn},
    net::SocketAddr,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Once,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use ahash::AHashSet;
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::{IntoResponse, Json, Response},
    routing::post,
};
use futures_util::{StreamExt, poll};
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    clock::VirtualClock,
    factories::OrderFactory,
    live::runner::{replace_system_event_sender, set_exec_event_sender},
    messages::{
        ExecutionEvent, ExecutionReport, SystemEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateFillReportsBuilder, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GeneratePositionStatusReports, ModifyOrder, QueryAccount, QueryOrder, SubmitOrder,
            SubmitOrderList, TradingCommand,
        },
        system::SocketState,
    },
    msgbus::{self, TypedHandler},
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_execution::engine::{ExecutionEngine, settlement::position_settlement_applied};
use nautilus_hyperliquid::{
    HyperliquidHttpClient, HyperliquidWebSocketClient,
    common::{
        consts::{HYPERLIQUID_CLIENT_ID, HYPERLIQUID_VENUE, NAUTILUS_BUILDER_ADDRESS},
        enums::{HyperliquidEnvironment, HyperliquidProductType},
        parse::{make_fill_trade_id, order_to_hyperliquid_request_with_asset},
    },
    config::HyperliquidExecutionClientConfig,
    execution::HyperliquidExecutionClient,
    http::{
        error::Error,
        models::{Cloid, HyperliquidFill},
        parse::{create_instrument_from_def, parse_outcome_instruments},
    },
    websocket::{messages::WsFillData, parse::parse_ws_fill_report},
};
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    execution::context::OrderContext,
    manager::{ExecutionManager, ExecutionManagerConfig, ReportClientCoverage},
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::QuoteTick,
    enums::{
        AccountType, ContingencyType, CurrencyType, LiquiditySide, OmsType, OrderSide, OrderStatus,
        OrderType, PositionSide, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderDeniedReason, OrderEventAny, OrderEventType, OrderFilled,
        OrderInitialized, OrderPendingCancel, OrderPendingUpdate, OrderSubmitted, OrderUpdated,
        PositionEvent,
        account::state::BALANCES_ARE_EQUITY_INFO_KEY,
        order::spec::{OrderCanceledSpec, OrderFilledSpec},
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, Symbol, TradeId, TraderId, VenueOrderId,
    },
    instruments::{CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny},
    orders::{
        LimitOrder, MarketOrder, Order, OrderAny, OrderList, OrderTestBuilder, StopMarketOrder,
    },
    position::{Position, PositionReplayEvent},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use nautilus_network::{
    http::{HttpClient, Method},
    websocket::TransportBackend,
};
use nautilus_testkit::clock::with_clock_hold;
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

#[derive(Clone)]
struct TestServerState {
    command_response_override: Arc<tokio::sync::Mutex<Option<Value>>>,
    exchange_request_count: Arc<tokio::sync::Mutex<usize>>,
    info_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    reject_info_requests: Arc<std::sync::atomic::AtomicBool>,
    ws_connections: Arc<AtomicUsize>,
    reject_ws_connections: Arc<std::sync::atomic::AtomicBool>,
    ws_subscriptions: Arc<tokio::sync::Mutex<Vec<Value>>>,
    ws_omit_open_orders_snapshot: Arc<std::sync::atomic::AtomicBool>,
    ws_snapshot_closed: Arc<tokio::sync::Notify>,
    last_exchange_action: Arc<tokio::sync::Mutex<Option<Value>>>,
    scheduled_cancel_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    reject_next_order: Arc<std::sync::atomic::AtomicBool>,
    /// Returns a `status="ok"` envelope whose inner `statuses[0]` carries a
    /// per-order `error` object on the next exchange call. This exercises
    /// the `extract_inner_error` path in the execution client, which is
    /// distinct from the top-level `status="err"` handled by `reject_next_order`.
    inner_order_error_next: Arc<std::sync::atomic::AtomicBool>,
    /// Optional override for the `cancel` response payload on the next
    /// exchange call (e.g. to simulate per-item errors in batch cancel).
    cancel_response_override: Arc<tokio::sync::Mutex<Option<Value>>>,
    /// Optional override for the `order` response payload on the next
    /// exchange call (e.g. to simulate per-order mixed status arrays).
    order_response_override: Arc<tokio::sync::Mutex<Option<Value>>>,
    /// Fail the next exchange call with an upstream error.
    fail_next_exchange: Arc<std::sync::atomic::AtomicBool>,
    /// Fail `frontendOpenOrders` info calls with a transport error (503) while
    /// positive, decrementing once per call. Use a large value to simulate a
    /// sustained outage.
    fail_frontend_open_orders_count: Arc<AtomicUsize>,
    /// Optional override for `frontendOpenOrders` info responses.
    frontend_open_orders_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    frontend_open_orders_dex_responses: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
    /// Optional override for `orderStatus` info responses.
    order_status_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    order_status_cloid_responses: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
    outcome_meta_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    /// Optional override for `spotClearinghouseState` info responses;
    /// defaults to `{"balances": []}` when unset.
    spot_clearinghouse_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    /// Optional override for `userAbstraction` info responses; defaults to `"disabled"`.
    user_abstraction_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    /// Optional override for `clearinghouseState` (perp) info responses.
    perp_clearinghouse_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    perp_clearinghouse_dex_responses: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
    /// Captures the `user` field from the most recent `clearinghouseState`
    /// request so tests can verify the address sent to the venue.
    last_clearinghouse_user: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Fail `userFills` info calls with a non-retryable error (400) while positive,
    /// decrementing once per call.
    fail_user_fills_count: Arc<AtomicUsize>,
    fail_historical_orders_count: Arc<AtomicUsize>,
    /// Optional override for `userFills` info responses; defaults to `[]`.
    user_fills_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    /// Optional override for `historicalOrders` info responses; defaults to `[]`.
    historical_orders_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    all_perp_metas_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    perp_dexs_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    reject_dex_info_requests: Arc<std::sync::atomic::AtomicBool>,
    rejected_dex_info_requests: Arc<tokio::sync::Mutex<AHashSet<String>>>,
    rate_limit_after: Arc<AtomicUsize>,
    /// When set, `handle_exchange` awaits `pause_release` before returning.
    /// Lets a test hold the response so it can assert on synchronous state
    /// established by the calling thread before the spawned action task can
    /// observe the response.
    pause_next_exchange: Arc<std::sync::atomic::AtomicBool>,
    pause_release: Arc<tokio::sync::Notify>,
    ws_post_paused: Arc<tokio::sync::Notify>,
    frame_during_paused_post:
        Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Value>>>>,
    pause_next_info: Arc<std::sync::atomic::AtomicBool>,
    pause_next_order_status: Arc<std::sync::atomic::AtomicBool>,
    pause_next_user_fills: Arc<std::sync::atomic::AtomicBool>,
    info_started: Arc<tokio::sync::Notify>,
    info_release: Arc<tokio::sync::Notify>,
    paused_info_finished: CancellationToken,
    stream_frames: tokio::sync::broadcast::Sender<Value>,
    /// Acknowledges WebSocket subscribe requests while set (the default), as the venue does.
    ack_subscriptions: Arc<std::sync::atomic::AtomicBool>,
    /// Message sent once after the next `userEvents` subscription acknowledgement, standing in
    /// for events the venue streams on the resumed subscription.
    frame_after_user_events_ack: Arc<tokio::sync::Mutex<Option<Value>>>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            command_response_override: Arc::new(tokio::sync::Mutex::new(None)),
            exchange_request_count: Arc::new(tokio::sync::Mutex::new(0)),
            info_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            reject_info_requests: Arc::default(),
            ws_connections: Arc::new(AtomicUsize::new(0)),
            reject_ws_connections: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ws_subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            ws_omit_open_orders_snapshot: Arc::default(),
            ws_snapshot_closed: Arc::default(),
            last_exchange_action: Arc::new(tokio::sync::Mutex::new(None)),
            scheduled_cancel_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            reject_next_order: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            inner_order_error_next: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancel_response_override: Arc::new(tokio::sync::Mutex::new(None)),
            order_response_override: Arc::new(tokio::sync::Mutex::new(None)),
            fail_next_exchange: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_frontend_open_orders_count: Arc::new(AtomicUsize::new(0)),
            frontend_open_orders_response: Arc::new(tokio::sync::Mutex::new(None)),
            frontend_open_orders_dex_responses: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            order_status_response: Arc::new(tokio::sync::Mutex::new(None)),
            order_status_cloid_responses: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            outcome_meta_response: Arc::new(tokio::sync::Mutex::new(None)),
            spot_clearinghouse_response: Arc::new(tokio::sync::Mutex::new(None)),
            user_abstraction_response: Arc::new(tokio::sync::Mutex::new(None)),
            perp_clearinghouse_response: Arc::new(tokio::sync::Mutex::new(None)),
            perp_clearinghouse_dex_responses: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            last_clearinghouse_user: Arc::new(tokio::sync::Mutex::new(None)),
            fail_user_fills_count: Arc::new(AtomicUsize::new(0)),
            fail_historical_orders_count: Arc::new(AtomicUsize::new(0)),
            user_fills_response: Arc::new(tokio::sync::Mutex::new(None)),
            historical_orders_response: Arc::new(tokio::sync::Mutex::new(None)),
            all_perp_metas_response: Arc::new(tokio::sync::Mutex::new(None)),
            perp_dexs_response: Arc::new(tokio::sync::Mutex::new(None)),
            reject_dex_info_requests: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            rejected_dex_info_requests: Arc::new(tokio::sync::Mutex::new(AHashSet::new())),
            rate_limit_after: Arc::new(AtomicUsize::new(usize::MAX)),
            pause_next_exchange: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pause_release: Arc::new(tokio::sync::Notify::new()),
            ws_post_paused: Arc::default(),
            frame_during_paused_post: Arc::default(),
            pause_next_info: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pause_next_order_status: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pause_next_user_fills: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            info_started: Arc::new(tokio::sync::Notify::new()),
            info_release: Arc::new(tokio::sync::Notify::new()),
            paused_info_finished: CancellationToken::new(),
            stream_frames: tokio::sync::broadcast::channel(16).0,
            ack_subscriptions: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            frame_after_user_events_ack: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }
}

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn perp_metas(builder_metas: impl IntoIterator<Item = Value>) -> Value {
    let mut metas = vec![load_json("http_meta_perp_sample.json")];
    metas.extend(builder_metas);
    Value::Array(metas)
}

fn builder_perp_meta(dex: &str, coins: &[&str]) -> Value {
    let universe = coins
        .iter()
        .map(|coin| {
            json!({
                "name": format!("{dex}:{coin}"),
                "szDecimals": 5,
                "maxLeverage": 10,
            })
        })
        .collect::<Vec<_>>();
    json!({"universe": universe})
}

fn frontend_order(coin: &str, oid: u64) -> Value {
    json!({
        "coin": coin,
        "side": "B",
        "limitPx": "100.0",
        "sz": "0.10000",
        "oid": oid,
        "timestamp": 1_700_000_000_000_u64,
        "origSz": "0.10000",
    })
}

fn clearinghouse_position(coin: &str) -> Value {
    json!({
        "assetPositions": [{
            "type": "oneWay",
            "position": {
                "coin": coin,
                "cumFunding": {
                    "allTime": "0.0",
                    "sinceOpen": "0.0",
                    "sinceChange": "0.0",
                },
                "entryPx": "100.0",
                "leverage": {"type": "cross", "value": 2},
                "liquidationPx": null,
                "marginUsed": "1.0",
                "maxLeverage": 10,
                "positionValue": "10.0",
                "returnOnEquity": "0.0",
                "szi": "0.10000",
                "unrealizedPnl": "0.0",
            },
        }],
    })
}

fn user_fill(coin: &str, oid: u64) -> Value {
    json!({
        "coin": coin,
        "px": "100.0",
        "sz": "0.10000",
        "side": "B",
        "time": 1_700_000_000_000_u64,
        "startPosition": "0",
        "dir": "Open Long",
        "closedPnl": "0",
        "hash": format!("0x{oid:064x}"),
        "oid": oid,
        "crossed": true,
        "fee": "0.01",
        "tid": oid,
        "feeToken": "USDC",
    })
}

fn settlement_fill(coin: &str, oid: u64, qty: &str, price: &str) -> Value {
    let mut fill = user_fill(coin, oid);
    fill["dir"] = json!("Settlement");
    fill["side"] = json!("A");
    fill["sz"] = json!(qty);
    fill["startPosition"] = json!(qty);
    fill["px"] = json!(price);
    fill
}

fn historical_order(coin: &str, oid: u64) -> Value {
    json!({
        "order": {
            "coin": coin,
            "side": "B",
            "limitPx": "100.0",
            "sz": "0",
            "oid": oid,
            "timestamp": 1_700_000_000_000_u64,
            "origSz": "0.10000",
            "reduceOnly": false,
            "orderType": "Limit",
            "tif": "Gtc",
            "cloid": null,
        },
        "status": "filled",
        "statusTimestamp": 1_700_000_000_001_u64,
    })
}

async fn wait_for_server(addr: SocketAddr, path: &str) {
    let health_url = format!("http://{addr}{path}");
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

async fn handle_info(State(state): State<TestServerState>, body: axum::body::Bytes) -> Response {
    let Ok(request_body): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid JSON"})),
        )
            .into_response();
    };

    let request_type = request_body
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("");
    state.info_requests.lock().await.push(request_body.clone());
    if state.reject_info_requests.load(Ordering::Relaxed) {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }

    if state.pause_next_info.swap(false, Ordering::AcqRel) {
        let _finished = state.paused_info_finished.clone().drop_guard();
        state.info_started.notify_one();
        state.info_release.notified().await;
    }

    let rejected_dex = request_body.get("dex").and_then(Value::as_str);
    let reject_named_dex = if let Some(dex) = rejected_dex {
        state.rejected_dex_info_requests.lock().await.contains(dex)
    } else {
        false
    };

    if (state.reject_dex_info_requests.load(Ordering::Relaxed) && rejected_dex.is_some())
        || reject_named_dex
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "unexpected dex request"})),
        )
            .into_response();
    }

    match request_type {
        "meta" => {
            let meta = load_json("http_meta_perp_sample.json");
            Json(meta).into_response()
        }
        "allPerpMetas" => {
            if let Some(body) = state.all_perp_metas_response.lock().await.clone() {
                Json(body).into_response()
            } else {
                let meta = load_json("http_meta_perp_sample.json");
                Json(json!([meta])).into_response()
            }
        }
        "perpDexs" => Json(
            state
                .perp_dexs_response
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| json!([null])),
        )
        .into_response(),
        "metaAndAssetCtxs" => {
            let meta = load_json("http_meta_perp_sample.json");
            Json(json!([meta, []])).into_response()
        }
        "spotMeta" => Json(json!({"universe": [], "tokens": []})).into_response(),
        "spotMetaAndAssetCtxs" => Json(json!([{"universe": [], "tokens": []}, []])).into_response(),
        "outcomeMeta" => Json(
            state
                .outcome_meta_response
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| json!({})),
        )
        .into_response(),
        "openOrders" => Json(json!([])).into_response(),
        "frontendOpenOrders" => {
            if state
                .fail_frontend_open_orders_count
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    if n > 0 { Some(n - 1) } else { None }
                })
                .is_ok()
            {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": "upstream unavailable"})),
                )
                    .into_response();
            }

            let response = if let Some(dex) = request_body.get("dex").and_then(Value::as_str) {
                state
                    .frontend_open_orders_dex_responses
                    .lock()
                    .await
                    .get(dex)
                    .cloned()
            } else {
                state.frontend_open_orders_response.lock().await.clone()
            };

            if let Some(body) = response {
                Json(body).into_response()
            } else {
                Json(json!([])).into_response()
            }
        }
        "orderStatus" => {
            if state.pause_next_order_status.swap(false, Ordering::AcqRel) {
                state.info_started.notify_one();
                state.info_release.notified().await;
            }

            let cloid_response = match request_body.get("oid").and_then(Value::as_str) {
                Some(cloid) => {
                    let responses = state.order_status_cloid_responses.lock().await;
                    responses.get(cloid).cloned()
                }
                None => None,
            };

            if let Some(body) = cloid_response {
                Json(body).into_response()
            } else if let Some(body) = state.order_status_response.lock().await.clone() {
                Json(body).into_response()
            } else {
                Json(json!({"status": "unknownOid"})).into_response()
            }
        }
        "userFills" => handle_info_user_fills(&state).await,
        "historicalOrders" => {
            if state
                .fail_historical_orders_count
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error": "historical orders rejected"})),
                )
                    .into_response();
            }

            if let Some(body) = state.historical_orders_response.lock().await.clone() {
                Json(body).into_response()
            } else {
                Json(json!([])).into_response()
            }
        }
        "userFees" => Json(json!({
            "userCrossRate": "0.00045",
            "userAddRate": "0.00015"
        }))
        .into_response(),
        "clearinghouseState" => {
            if let Some(user) = request_body.get("user").and_then(|u| u.as_str()) {
                *state.last_clearinghouse_user.lock().await = Some(user.to_string());
            }

            let response = if let Some(dex) = request_body.get("dex").and_then(Value::as_str) {
                state
                    .perp_clearinghouse_dex_responses
                    .lock()
                    .await
                    .get(dex)
                    .cloned()
            } else {
                state.perp_clearinghouse_response.lock().await.clone()
            };

            if let Some(body) = response {
                return Json(body).into_response();
            }

            Json(json!({
                "marginSummary": {
                    "accountValue": "10000.0",
                    "totalMarginUsed": "0.0",
                    "totalNtlPos": "0.0",
                    "totalRawUsd": "10000.0"
                },
                "crossMarginSummary": {
                    "accountValue": "10000.0",
                    "totalMarginUsed": "0.0",
                    "totalNtlPos": "0.0",
                    "totalRawUsd": "10000.0"
                },
                "crossMaintenanceMarginUsed": "0.0",
                "withdrawable": "10000.0",
                "assetPositions": []
            }))
            .into_response()
        }
        "spotClearinghouseState" => {
            if let Some(body) = state.spot_clearinghouse_response.lock().await.clone() {
                Json(body).into_response()
            } else {
                Json(json!({"balances": []})).into_response()
            }
        }
        "userAbstraction" => {
            let custom = state.user_abstraction_response.lock().await.clone();
            Json(custom.unwrap_or_else(|| json!("disabled"))).into_response()
        }
        _ => Json(json!({})).into_response(),
    }
}

async fn handle_info_user_fills(state: &TestServerState) -> Response {
    if state.pause_next_user_fills.swap(false, Ordering::AcqRel) {
        // Queue for the release before reporting the pause, so paused requests resume in order
        let mut release = std::pin::pin!(state.info_release.notified());
        release.as_mut().enable();
        state.info_started.notify_one();
        release.await;
    }

    if state
        .fail_user_fills_count
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            if n > 0 { Some(n - 1) } else { None }
        })
        .is_ok()
    {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": "user fills rejected"})),
        )
            .into_response();
    }

    if let Some(body) = state.user_fills_response.lock().await.clone() {
        Json(body).into_response()
    } else {
        Json(json!([])).into_response()
    }
}

async fn handle_exchange(
    State(state): State<TestServerState>,
    body: axum::body::Bytes,
) -> Response {
    // Increment the counter and release the lock immediately so an
    // arbitrarily long pause inside this handler (see `pause_next_exchange`)
    // does not block tests that read the counter.
    let count_snapshot = {
        let mut count = state.exchange_request_count.lock().await;
        *count += 1;
        *count
    };

    let limit_after = state.rate_limit_after.load(Ordering::Relaxed);
    if count_snapshot > limit_after {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "status": "err",
                "response": {
                    "type": "error",
                    "data": "Rate limit exceeded"
                }
            })),
        )
            .into_response();
    }

    let Ok(request_body): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "err",
                "response": {
                    "type": "error",
                    "data": "Invalid JSON body"
                }
            })),
        )
            .into_response();
    };

    if let Some(action) = request_body.get("action") {
        *state.last_exchange_action.lock().await = Some(action.clone());
        if action["type"] == "scheduleCancel" {
            state
                .scheduled_cancel_requests
                .lock()
                .await
                .push(request_body.clone());
        }
    }

    // Validate signed request format
    if request_body.get("action").is_none()
        || request_body.get("nonce").is_none()
        || request_body.get("signature").is_none()
    {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({
                "status": "err",
                "response": {
                    "type": "error",
                    "data": "Missing required fields: action, nonce, or signature"
                }
            })),
        )
            .into_response();
    }

    if state.fail_next_exchange.swap(false, Ordering::Relaxed) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "upstream unavailable"})),
        )
            .into_response();
    }

    // Gate before the reject/inner-error returns (not just the success path)
    // so a test can hold any response shape while it asserts on state the
    // calling thread set synchronously, before the spawned task sees the reply.
    if state.pause_next_exchange.swap(false, Ordering::Relaxed) {
        state.pause_release.notified().await;
    }

    if state.reject_next_order.swap(false, Ordering::Relaxed) {
        return Json(json!({
            "status": "err",
            "response": {
                "type": "error",
                "data": "Order rejected: insufficient margin"
            }
        }))
        .into_response();
    }

    let action = request_body.get("action").unwrap();
    let action_type = action.get("type").and_then(|t| t.as_str());

    if state.inner_order_error_next.swap(false, Ordering::Relaxed) {
        // Match the response `type` to the action type so the inner-error
        // shape mirrors what the venue would actually emit.
        let response_type = match action_type {
            Some("modify") => "modify",
            Some("cancel" | "cancelByCloid") => "cancel",
            _ => "order",
        };
        return Json(json!({
            "status": "ok",
            "response": {
                "type": response_type,
                "data": {
                    "statuses": [{
                        "error": "Order rejected: insufficient margin"
                    }]
                }
            }
        }))
        .into_response();
    }

    match action_type {
        Some("order") => {
            if let Some(body) = state.order_response_override.lock().await.take() {
                return Json(body).into_response();
            }
            Json(json!({
                "status": "ok",
                "response": {
                    "type": "order",
                    "data": {
                        "statuses": [{
                            "resting": {
                                "oid": 12345
                            }
                        }]
                    }
                }
            }))
            .into_response()
        }
        Some("cancel" | "cancelByCloid") => {
            if let Some(body) = state.cancel_response_override.lock().await.take() {
                return Json(body).into_response();
            }
            Json(json!({
                "status": "ok",
                "response": {
                    "type": "cancel",
                    "data": {
                        "statuses": ["success"]
                    }
                }
            }))
            .into_response()
        }
        Some("scheduleCancel") => {
            Json(load_json("schedule_cancel.json")["success"].clone()).into_response()
        }
        Some("modify") => Json(json!({
            "status": "ok",
            "response": {
                "type": "modify",
                "data": {
                    "statuses": [{
                        "resting": {
                            "oid": 12346
                        }
                    }]
                }
            }
        }))
        .into_response(),
        Some("updateLeverage") => Json(json!({
            "status": "ok",
            "response": {
                "type": "updateLeverage",
                "data": {}
            }
        }))
        .into_response(),
        _ => Json(json!({
            "status": "err",
            "response": {
                "type": "error",
                "data": format!("Unknown action type: {action_type:?}")
            }
        }))
        .into_response(),
    }
}

async fn handle_health() -> impl IntoResponse {
    axum::http::StatusCode::OK
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    if state.reject_ws_connections.load(Ordering::Relaxed) {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    state.ws_connections.fetch_add(1, Ordering::Relaxed);
    ws.on_upgrade(move |socket| handle_ws_socket(socket, state))
}

async fn handle_ws_post(socket: &mut WebSocket, state: &TestServerState, payload: &Value) -> bool {
    let id = payload.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let Some(action) = payload
        .get("request")
        .and_then(|v| v.get("payload"))
        .and_then(|v| v.get("action"))
    else {
        let response = json!({
            "channel": "post",
            "data": {
                "id": id,
                "response": {
                    "type": "error",
                    "payload": "Missing signed action payload"
                }
            }
        });
        return socket
            .send(Message::Text(response.to_string().into()))
            .await
            .is_ok();
    };

    let count_snapshot = {
        let mut count = state.exchange_request_count.lock().await;
        *count += 1;
        *count
    };

    let limit_after = state.rate_limit_after.load(Ordering::Relaxed);
    if count_snapshot > limit_after {
        return send_ws_post_error_response(socket, id, "429 Too Many Requests").await;
    }

    *state.last_exchange_action.lock().await = Some(action.clone());

    if state.fail_next_exchange.swap(false, Ordering::Relaxed) {
        return send_ws_post_error_response(socket, id, "503 Service Unavailable").await;
    }

    // Gate before the reject/inner-error returns (not just the success path)
    // so a test can hold any response shape while it asserts on state the
    // calling thread set synchronously, before the spawned task sees the reply.
    if !wait_for_ws_post_release(socket, state).await {
        return false;
    }

    if state.reject_next_order.swap(false, Ordering::Relaxed) {
        let response = json!({
            "status": "err",
            "response": {
                "type": "error",
                "data": "Order rejected: insufficient margin"
            }
        });
        return send_ws_post_action_response(socket, id, response).await;
    }

    let action_type = action.get("type").and_then(|t| t.as_str());

    if state.inner_order_error_next.swap(false, Ordering::Relaxed) {
        let response_type = match action_type {
            Some("modify") => "modify",
            Some("cancel" | "cancelByCloid") => "cancel",
            _ => "order",
        };
        let response = json!({
            "status": "ok",
            "response": {
                "type": response_type,
                "data": {
                    "statuses": [{
                        "error": "Order rejected: insufficient margin"
                    }]
                }
            }
        });
        return send_ws_post_action_response(socket, id, response).await;
    }

    if let Some(response) = state.command_response_override.lock().await.take() {
        if !send_ws_post_action_response(socket, id, response.clone()).await {
            return false;
        }
        return send_ws_post_action_response(socket, id, response).await;
    }

    let response = match action_type {
        Some("order") => {
            if let Some(body) = state.order_response_override.lock().await.take() {
                body
            } else {
                json!({
                    "status": "ok",
                    "response": {
                        "type": "order",
                        "data": {
                            "statuses": [{
                                "resting": {
                                    "oid": 12345
                                }
                            }]
                        }
                    }
                })
            }
        }
        Some("cancel" | "cancelByCloid") => {
            if let Some(body) = state.cancel_response_override.lock().await.take() {
                body
            } else {
                json!({
                    "status": "ok",
                    "response": {
                        "type": "cancel",
                        "data": {
                            "statuses": ["success"]
                        }
                    }
                })
            }
        }
        Some("modify") => json!({
            "status": "ok",
            "response": {
                "type": "modify",
                "data": {
                    "statuses": [{
                        "resting": {
                            "oid": 12346
                        }
                    }]
                }
            }
        }),
        Some("updateLeverage") => json!({
            "status": "ok",
            "response": {
                "type": "updateLeverage",
                "data": {}
            }
        }),
        _ => json!({
            "status": "err",
            "response": {
                "type": "error",
                "data": format!("Unknown action type: {action_type:?}")
            }
        }),
    };

    send_ws_post_action_response(socket, id, response).await
}

async fn send_ws_post_action_response(socket: &mut WebSocket, id: u64, payload: Value) -> bool {
    let response = json!({
        "channel": "post",
        "data": {
            "id": id,
            "response": {
                "type": "action",
                "payload": payload
            }
        }
    });
    socket
        .send(Message::Text(response.to_string().into()))
        .await
        .is_ok()
}

async fn send_ws_post_error_response(socket: &mut WebSocket, id: u64, payload: &str) -> bool {
    let response = json!({
        "channel": "post",
        "data": {
            "id": id,
            "response": {
                "type": "error",
                "payload": payload
            }
        }
    });
    socket
        .send(Message::Text(response.to_string().into()))
        .await
        .is_ok()
}

async fn send_ws_subscription_response(
    socket: &mut WebSocket,
    state: &TestServerState,
    payload: &Value,
) -> bool {
    state
        .ws_subscriptions
        .lock()
        .await
        .push(payload["subscription"].clone());

    if !state.ack_subscriptions.load(Ordering::Relaxed) {
        return true;
    }

    let response = if payload["subscription"]["type"] == "spotState" {
        let mut response =
            load_json("ws_account_states.json")["spot_subscription_response"].clone();
        response["data"]["subscription"]["user"] = payload["subscription"]["user"].clone();
        response
    } else {
        json!({
            "channel": "subscriptionResponse",
            "data": {
                "method": "subscribe",
                "subscription": payload["subscription"],
            },
        })
    };

    if socket
        .send(Message::Text(response.to_string().into()))
        .await
        .is_err()
    {
        return false;
    }

    let streamed = match payload["subscription"]["type"].as_str() {
        Some("userEvents") => state.frame_after_user_events_ack.lock().await.take(),
        Some("openOrders" | "allDexsClearinghouseState") => {
            ws_reconciliation_snapshot(state, &payload["subscription"]).await
        }
        _ => None,
    };

    match streamed {
        Some(message) => socket
            .send(Message::Text(message.to_string().into()))
            .await
            .is_ok(),
        None => true,
    }
}

async fn ws_reconciliation_snapshot(
    state: &TestServerState,
    subscription: &Value,
) -> Option<Value> {
    let user = &subscription["user"];

    if let Some(dex) = subscription["dex"].as_str() {
        if state.ws_omit_open_orders_snapshot.load(Ordering::Relaxed) {
            return None;
        }

        let orders = state
            .frontend_open_orders_dex_responses
            .lock()
            .await
            .get(dex)
            .cloned()
            .unwrap_or_else(|| json!([]));
        return Some(json!({
            "channel": "openOrders",
            "data": {"user": user, "dex": dex, "orders": orders},
        }));
    }

    let primary = state
        .perp_clearinghouse_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| json!({"assetPositions": []}));
    let dexes = state.perp_dexs_response.lock().await.clone().unwrap();
    let states = state.perp_clearinghouse_dex_responses.lock().await;
    let mut clearinghouse_states = vec![json!(["", primary])];

    for dex in dexes.as_array().unwrap().iter().skip(1) {
        let name = dex["name"].as_str().unwrap();
        let snapshot = states
            .get(name)
            .cloned()
            .unwrap_or_else(|| json!({"assetPositions": []}));
        clearinghouse_states.push(json!([name, snapshot]));
    }

    Some(json!({
        "channel": "allDexsClearinghouseState",
        "data": {"user": user, "clearinghouseStates": clearinghouse_states},
    }))
}

async fn handle_ws_socket(mut socket: WebSocket, state: TestServerState) {
    let mut frames = state.stream_frames.subscribe();
    let mut subscribed = false;
    let mut reconciliation = false;

    loop {
        let message = tokio::select! {
            message = socket.next() => {
                let Some(message) = message else { break };
                message
            }
            // The client drops frames that arrive before it loads instruments and subscribes
            Ok(frame) = frames.recv(), if subscribed => {
                if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let Ok(message) = message else { break };
        match message {
            Message::Text(text)
                if !handle_ws_command(
                    &mut socket,
                    &state,
                    &text,
                    &mut subscribed,
                    &mut reconciliation,
                )
                .await =>
            {
                break;
            }
            // Inner if consumes `data`, cannot hoist into a match guard
            #[allow(clippy::collapsible_match)]
            Message::Ping(data) => {
                if socket.send(Message::Pong(data)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    if reconciliation {
        state.ws_snapshot_closed.notify_one();
    }
}

async fn wait_for_ws_post_release(socket: &mut WebSocket, state: &TestServerState) -> bool {
    if !state.pause_next_exchange.swap(false, Ordering::Relaxed) {
        return true;
    }

    let frame = state.frame_during_paused_post.lock().await.take();
    state.ws_post_paused.notify_one();

    if let Some(frame) = frame {
        let Ok(frame) = frame.await else { return false };

        if socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .is_err()
        {
            return false;
        }
    }

    state.pause_release.notified().await;
    true
}

async fn handle_ws_command(
    socket: &mut WebSocket,
    state: &TestServerState,
    text: &str,
    subscribed: &mut bool,
    reconciliation: &mut bool,
) -> bool {
    let Ok(payload) = serde_json::from_str::<Value>(text) else {
        return true;
    };

    match payload["method"].as_str() {
        Some("ping") => {
            let pong = json!({"channel": "pong"});
            socket
                .send(Message::Text(pong.to_string().into()))
                .await
                .is_ok()
        }
        Some("subscribe") => {
            *subscribed = true;
            *reconciliation |= matches!(
                payload["subscription"]["type"].as_str(),
                Some("openOrders" | "allDexsClearinghouseState")
            );
            send_ws_subscription_response(socket, state, &payload).await
        }
        Some("post") => handle_ws_post(socket, state, &payload).await,
        _ => true,
    }
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/info", post(handle_info))
        .route("/exchange", post(handle_exchange))
        .route("/health", axum::routing::get(handle_health))
        .route("/ws", axum::routing::get(handle_ws_upgrade))
        .with_state(state)
}

async fn start_mock_server(state: TestServerState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let router = create_test_router(state);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/health").await;
    addr
}

struct TestExchangeClient {
    client: HttpClient,
    base_url: String,
}

impl TestExchangeClient {
    fn new(base_url: String) -> Self {
        let client = HttpClient::builder()
            .headers(HashMap::from([(
                "Content-Type".to_string(),
                "application/json".to_string(),
            )]))
            .build()
            .unwrap();

        Self { client, base_url }
    }

    async fn send_exchange_action(&self, action: Value) -> Result<Value, String> {
        let url = format!("{}/exchange", self.base_url);

        let request = json!({
            "action": action,
            "nonce": 1_234_567_890_000_u64,
            "signature": {
                "r": "0x1234567890abcdef",
                "s": "0xfedcba0987654321",
                "v": 27
            }
        });

        let body = serde_json::to_vec(&request).map_err(|e| e.to_string())?;

        let response = self
            .client
            .request(Method::POST, url, None, None, Some(body), None, None)
            .await
            .map_err(|e| e.to_string())?;

        serde_json::from_slice(&response.body).map_err(|e| e.to_string())
    }

    async fn submit_order(
        &self,
        asset: u32,
        is_buy: bool,
        sz: &str,
        limit_px: &str,
    ) -> Result<Value, String> {
        let action = json!({
            "type": "order",
            "orders": [{
                "a": asset,
                "b": is_buy,
                "p": limit_px,
                "s": sz,
                "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na"
        });

        self.send_exchange_action(action).await
    }

    async fn cancel_order(&self, asset: u32, oid: u64) -> Result<Value, String> {
        let action = json!({
            "type": "cancel",
            "cancels": [{
                "a": asset,
                "o": oid
            }]
        });

        self.send_exchange_action(action).await
    }

    async fn cancel_by_cloid(&self, asset: u32, cloid: &str) -> Result<Value, String> {
        let action = json!({
            "type": "cancelByCloid",
            "cancels": [{
                "asset": asset,
                "cloid": cloid
            }]
        });

        self.send_exchange_action(action).await
    }

    async fn modify_order(
        &self,
        oid: u64,
        asset: u32,
        is_buy: bool,
        sz: &str,
        limit_px: &str,
    ) -> Result<Value, String> {
        let action = json!({
            "type": "modify",
            "oid": oid,
            "order": {
                "a": asset,
                "b": is_buy,
                "p": limit_px,
                "s": sz,
                "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }
        });

        self.send_exchange_action(action).await
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_success() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let result = client.submit_order(0, true, "0.1", "50000.0").await;

    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.get("status").unwrap().as_str().unwrap(), "ok");

    let data = &response["response"]["data"];
    assert!(data["statuses"][0]["resting"]["oid"].is_u64());
}

#[rstest]
#[tokio::test]
async fn test_submit_order_rejection() {
    let state = TestServerState::default();
    state.reject_next_order.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let result = client.submit_order(0, true, "0.1", "50000.0").await;

    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.get("status").unwrap().as_str().unwrap(), "err");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_stores_action() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let _ = client.submit_order(0, true, "0.5", "48000.0").await;

    let last_action = state.last_exchange_action.lock().await;
    let action = last_action.as_ref().unwrap();

    assert_eq!(action.get("type").unwrap().as_str().unwrap(), "order");
    assert!(action.get("orders").is_some());
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_by_oid() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let result = client.cancel_order(0, 12345).await;

    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.get("status").unwrap().as_str().unwrap(), "ok");
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_by_cloid() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let result = client.cancel_by_cloid(0, "my-order-123").await;

    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.get("status").unwrap().as_str().unwrap(), "ok");
}

#[rstest]
#[tokio::test]
async fn test_cancel_stores_action() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let _ = client.cancel_order(0, 99999).await;

    let last_action = state.last_exchange_action.lock().await;
    let action = last_action.as_ref().unwrap();

    assert_eq!(action.get("type").unwrap().as_str().unwrap(), "cancel");
}

#[rstest]
#[tokio::test]
async fn test_modify_order_success() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let result = client.modify_order(12345, 0, true, "0.2", "51000.0").await;

    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.get("status").unwrap().as_str().unwrap(), "ok");

    let data = &response["response"]["data"];
    assert!(data["statuses"][0]["resting"]["oid"].is_u64());
}

#[rstest]
#[tokio::test]
async fn test_modify_stores_action() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));
    let _ = client.modify_order(12345, 0, false, "0.3", "52000.0").await;

    let last_action = state.last_exchange_action.lock().await;
    let action = last_action.as_ref().unwrap();

    assert_eq!(action.get("type").unwrap().as_str().unwrap(), "modify");
    assert_eq!(action.get("oid").unwrap().as_u64().unwrap(), 12345);
}

#[rstest]
#[tokio::test]
async fn test_exchange_rate_limiting() {
    let state = TestServerState::default();
    state.rate_limit_after.store(2, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));

    assert!(client.submit_order(0, true, "0.1", "50000.0").await.is_ok());
    assert!(client.submit_order(0, true, "0.1", "50000.0").await.is_ok());

    // Third triggers rate limit
    let result = client.submit_order(0, true, "0.1", "50000.0").await;
    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.get("status").unwrap().as_str().unwrap(), "err");
}

#[rstest]
#[tokio::test]
async fn test_exchange_request_count() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));

    let _ = client.submit_order(0, true, "0.1", "50000.0").await;
    let _ = client.cancel_order(0, 12345).await;
    let _ = client.modify_order(12345, 0, true, "0.2", "51000.0").await;

    assert_eq!(*state.exchange_request_count.lock().await, 3);
}

#[rstest]
#[tokio::test]
async fn test_multiple_orders_in_sequence() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestExchangeClient::new(format!("http://{addr}"));

    for i in 0..5 {
        let result = client
            .submit_order(i, i % 2 == 0, "0.1", &format!("{}.0", 50000 + i * 100))
            .await;
        assert!(result.is_ok());
    }

    assert_eq!(*state.exchange_request_count.lock().await, 5);
}

const TEST_PRIVATE_KEY: &str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

fn create_test_exec_config(addr: SocketAddr) -> HyperliquidExecutionClientConfig {
    HyperliquidExecutionClientConfig {
        private_key: Some(TEST_PRIVATE_KEY.into()),
        base_url_http: Some(format!("http://{addr}/info")),
        base_url_exchange: Some(format!("http://{addr}/exchange")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        environment: HyperliquidEnvironment::Mainnet,
        ws_post_timeout_secs: 15,
        ..HyperliquidExecutionClientConfig::default()
    }
}

fn assert_valid_cloid(cloid: &str) {
    assert!(cloid.starts_with("0x"));
    assert_eq!(cloid.len(), 34);
    assert!(cloid[2..].chars().all(|c| c.is_ascii_hexdigit()));
    assert!(cloid[2..].chars().all(|c| !c.is_ascii_uppercase()));
}

async fn create_test_trade_signer(addr: SocketAddr) -> HyperliquidHttpClient {
    let mut signer = HyperliquidHttpClient::from_credentials(
        TEST_PRIVATE_KEY,
        None,
        HyperliquidEnvironment::Mainnet,
        15,
        None,
    )
    .unwrap();
    signer.set_base_info_url(format!("http://{addr}/info"));
    signer.set_base_exchange_url(format!("http://{addr}/exchange"));
    signer.set_account_id(AccountId::from("HYPERLIQUID-001"));

    let instruments = signer.request_instruments().await.unwrap();
    for instrument in instruments {
        signer.cache_instrument(&instrument);
    }

    signer
}

#[rstest]
#[case::normalized(
    true,
    OrderType::StopLimit,
    Some("54321.9"),
    "56789.6",
    "54322",
    "56790"
)]
#[case::passthrough(
    false,
    OrderType::StopLimit,
    Some("4321.700"),
    "6789.400",
    "4321.7",
    "6789.4"
)]
#[case::trigger_market(true, OrderType::MarketIfTouched, None, "56789.6", "56506", "56790")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_direct_submit_order_reports_submitted_prices(
    #[values(false, true)] websocket: bool,
    #[case] normalize_prices: bool,
    #[case] order_type: OrderType,
    #[case] price: Option<&str>,
    #[case] trigger_price: &str,
    #[case] submitted_price: &str,
    #[case] submitted_trigger_price: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut client = create_test_trade_signer(addr).await;
    client.set_normalize_prices(normalize_prices);
    client.set_include_builder_attribution(false);
    let ws_client = connect_direct_submit_ws(addr, websocket).await;

    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let client_order_id = ClientOrderId::new("O-DIRECT-STOP-LIMIT");
    let quantity = Quantity::from("0.00024");

    let report = if let Some(ws_client) = &ws_client {
        ws_client
            .submit_order(
                &client,
                instrument_id,
                client_order_id,
                OrderSide::Sell,
                order_type,
                quantity,
                TimeInForce::Gtc,
                price.map(Price::from),
                Some(Price::from(trigger_price)),
                false,
                true,
            )
            .await
            .unwrap()
            .unwrap()
    } else {
        client
            .submit_order(
                instrument_id,
                client_order_id,
                OrderSide::Sell,
                order_type,
                quantity,
                TimeInForce::Gtc,
                price.map(Price::from),
                Some(Price::from(trigger_price)),
                false,
                true,
            )
            .await
            .unwrap()
    };

    if let Some(mut ws_client) = ws_client {
        ws_client.disconnect().await.unwrap();
    }

    let cloid = client
        .cached_client_order_id_cloid(&client_order_id)
        .unwrap()
        .to_hex();
    let is_market = order_type == OrderType::MarketIfTouched;
    assert_eq!(
        *state.last_exchange_action.lock().await,
        Some(json!({
            "type": "order",
            "grouping": "na",
            "orders": [{
                "a": 0, "b": false, "p": submitted_price, "s": "0.00024", "r": true,
                "t": {"trigger": {
                    "isMarket": is_market, "triggerPx": submitted_trigger_price,
                    "tpsl": if is_market { "tp" } else { "sl" }
                }},
                "c": cloid
            }]
        }))
    );
    assert_eq!(report.account_id, AccountId::from("HYPERLIQUID-001"));
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.order_type, order_type);
    assert_eq!(report.time_in_force, TimeInForce::Gtc);
    assert_eq!(report.order_side, Some(OrderSide::Sell));
    assert_eq!(report.quantity, quantity);
    assert_eq!(report.filled_qty, Quantity::zero(5));
    assert_eq!(report.trigger_type, Some(TriggerType::Default));
    assert_eq!(report.price, price.map(|_| Price::from(submitted_price)));
    assert_eq!(
        report.trigger_price,
        Some(Price::from(submitted_trigger_price))
    );

    let precision = if normalize_prices { 1 } else { 3 };
    assert_eq!(
        report.price.map(|price| price.precision),
        price.map(|_| precision)
    );
    assert_eq!(report.trigger_price.unwrap().precision, precision);
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_direct_submit_orders_reports_submitted_prices_and_identity(
    #[values(false, true)] websocket: bool,
    #[values(false, true)] linked: bool,
) {
    let state = TestServerState::default();
    let statuses = json!([
        {"filled": {"oid": 101, "totalSz": "0.0012", "avgPx": "57000"}},
        if linked { json!("waitingForFill") } else { json!({"resting": {"oid": 202}}) },
        {"resting": {"oid": 303}}
    ]);
    *state.order_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {"type": "order", "data": {"statuses": statuses}}
    }));
    let addr = start_mock_server(state.clone()).await;
    let mut client = create_test_trade_signer(addr).await;
    client.set_include_builder_attribution(false);
    let ws_client = connect_direct_submit_ws(addr, websocket).await;

    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let parent_id = ClientOrderId::new("O-DIRECT-BATCH-ENTRY");
    let stop_id = ClientOrderId::new("O-DIRECT-BATCH-STOP");
    let touched_id = ClientOrderId::new("O-DIRECT-BATCH-TOUCHED");
    let mut entry = OrderTestBuilder::new(OrderType::Market);
    entry
        .instrument_id(instrument_id)
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.00120"))
        .time_in_force(TimeInForce::Ioc);
    let mut stop = OrderTestBuilder::new(OrderType::StopLimit);
    stop.instrument_id(instrument_id)
        .client_order_id(stop_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.00110"))
        .price(Price::from("54321.9"))
        .trigger_price(Price::from("54325.8"))
        .trigger_type(TriggerType::LastPrice)
        .reduce_only(true)
        .time_in_force(TimeInForce::Gtc);
    let mut touched = OrderTestBuilder::new(OrderType::MarketIfTouched);
    touched
        .instrument_id(instrument_id)
        .client_order_id(touched_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.00100"))
        .trigger_price(Price::from("58234.7"))
        .trigger_type(TriggerType::LastPrice)
        .reduce_only(true)
        .time_in_force(TimeInForce::Gtc);

    if linked {
        entry
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![stop_id, touched_id]);
        stop.contingency_type(ContingencyType::Ouo)
            .parent_order_id(parent_id)
            .linked_order_ids(vec![touched_id]);
        touched
            .contingency_type(ContingencyType::Ouo)
            .parent_order_id(parent_id)
            .linked_order_ids(vec![stop_id]);
    }

    let orders = [entry.build(), stop.build(), touched.build()];
    let orders = [&orders[0], &orders[1], &orders[2]];
    let reports = if let Some(mut ws_client) = ws_client {
        let reports = ws_client.submit_orders(&client, &orders).await.unwrap();
        ws_client.disconnect().await.unwrap();
        reports
    } else {
        client.submit_orders(&orders).await.unwrap()
    };

    let [entry_cloid, stop_cloid, touched_cloid] = orders.map(|order| {
        client
            .cached_client_order_id_cloid(&order.client_order_id())
            .unwrap()
            .to_hex()
    });

    assert_eq!(
        *state.last_exchange_action.lock().await,
        Some(json!({
            "type": "order",
            "grouping": if linked { "normalTpsl" } else { "na" },
            "orders": [
                {
                    "a": 0, "b": true, "p": "0", "s": "0.0012", "r": false,
                    "t": {"limit": {"tif": "Ioc"}}, "c": entry_cloid
                },
                {
                    "a": 0, "b": false, "p": "54322", "s": "0.0011", "r": true,
                    "t": {"trigger": {"isMarket": false, "triggerPx": "54326", "tpsl": "sl"}},
                    "c": stop_cloid
                },
                {
                    "a": 0, "b": false, "p": "57944", "s": "0.001", "r": true,
                    "t": {"trigger": {"isMarket": true, "triggerPx": "58235", "tpsl": "tp"}},
                    "c": touched_cloid
                }
            ]
        }))
    );

    assert_eq!(reports.len(), if linked { 2 } else { 3 });
    let entry = &reports[0];
    assert_eq!(entry.client_order_id, Some(parent_id));
    assert_eq!(entry.venue_order_id, VenueOrderId::from("101"));
    assert_eq!(entry.order_status, OrderStatus::Filled);
    assert_eq!(entry.order_type, OrderType::Market);
    assert_eq!(entry.quantity, Quantity::from("0.00120"));
    assert_eq!(entry.filled_qty, Quantity::from("0.00120"));
    assert_eq!(entry.price, None);
    assert_eq!(entry.trigger_price, None);

    if !linked {
        let stop = &reports[1];
        assert_eq!(stop.client_order_id, Some(stop_id));
        assert_eq!(stop.venue_order_id, VenueOrderId::from("202"));
        assert_eq!(stop.order_status, OrderStatus::Accepted);
        assert_eq!(stop.order_type, OrderType::StopLimit);
        assert_eq!(stop.quantity, Quantity::from("0.00110"));
        assert_eq!(stop.filled_qty, Quantity::zero(5));
        assert_eq!(stop.price, Some(Price::from("54322")));
        assert_eq!(stop.trigger_price, Some(Price::from("54326")));
    }

    let touched = reports.last().unwrap();
    assert_eq!(touched.client_order_id, Some(touched_id));
    assert_eq!(touched.venue_order_id, VenueOrderId::from("303"));
    assert_eq!(touched.order_status, OrderStatus::Accepted);
    assert_eq!(touched.order_type, OrderType::MarketIfTouched);
    assert_eq!(touched.quantity, Quantity::from("0.00100"));
    assert_eq!(touched.filled_qty, Quantity::zero(5));
    assert_eq!(touched.price, None);
    assert_eq!(touched.trigger_price, Some(Price::from("58235")));
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_direct_submit_orders_preserves_venue_rejection(
    #[values(false, true)] websocket: bool,
) {
    let state = TestServerState::default();
    *state.order_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "order",
            "data": {"statuses": [
                {"resting": {"oid": 101}},
                {"error": "Order rejected: insufficient margin"}
            ]}
        }
    }));
    let addr = start_mock_server(state.clone()).await;
    let client = create_test_trade_signer(addr).await;
    let ws_client = connect_direct_submit_ws(addr, websocket).await;

    let first = make_limit_order("O-BATCH-FIRST");
    let second = make_limit_order("O-BATCH-REJECTED");
    let orders = [&first, &second];
    let response = if let Some(mut ws_client) = ws_client {
        let response = ws_client.submit_orders(&client, &orders).await;
        ws_client.disconnect().await.unwrap();
        response
    } else {
        client.submit_orders(&orders).await
    };

    let error = response.unwrap_err().to_string();
    assert!(
        error.contains("Order rejected: insufficient margin"),
        "{error}"
    );
    assert_eq!(
        state.last_exchange_action.lock().await.as_ref().unwrap()["orders"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

async fn connect_direct_submit_ws(
    addr: SocketAddr,
    websocket: bool,
) -> Option<HyperliquidWebSocketClient> {
    if !websocket {
        return None;
    }

    let mut client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    client.set_post_timeout(Duration::from_secs(15));
    client.connect().await.unwrap();
    Some(client)
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_http_modify_order_uses_cached_cloid_target_without_venue_order_id() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;

    let modify_coid = ClientOrderId::new("O-HTTP-MODIFY-CLOID-NO-VOI");
    let modify_cloid = signer
        .get_or_generate_client_order_id_cloid(modify_coid)
        .to_hex();

    signer
        .modify_order(
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            None,
            OrderSide::Sell,
            OrderType::Limit,
            Price::from("56800.0"),
            Quantity::from("0.0002"),
            None,
            true,
            true,
            TimeInForce::Gtc,
            Some(modify_coid),
        )
        .await
        .unwrap();

    let modify_action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing modify action");
    let modify_order = &modify_action["order"];

    assert_eq!(
        modify_action.get("type").and_then(|v| v.as_str()),
        Some("modify"),
    );
    assert_eq!(
        modify_action.get("oid").and_then(|v| v.as_str()),
        Some(modify_cloid.as_str()),
    );
    assert_eq!(
        modify_order.get("c").and_then(|v| v.as_str()),
        Some(modify_cloid.as_str()),
    );
    assert_valid_cloid(&modify_cloid);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_http_modify_order_uses_numeric_venue_order_id_without_cached_cloid() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let modify_coid = ClientOrderId::new("O-HTTP-MODIFY-OID-FALLBACK");

    signer
        .modify_order(
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            Some(VenueOrderId::from("876543")),
            OrderSide::Sell,
            OrderType::Limit,
            Price::from("56800.0"),
            Quantity::from("0.0002"),
            None,
            true,
            true,
            TimeInForce::Gtc,
            Some(modify_coid),
        )
        .await
        .unwrap();

    let modify_action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing modify action");
    let modify_cloid = signer
        .cached_client_order_id_cloid(&modify_coid)
        .expect("missing modify cloid")
        .to_hex();

    assert_eq!(
        modify_action.get("type").and_then(|v| v.as_str()),
        Some("modify"),
    );
    assert_eq!(
        modify_action.get("oid").and_then(|v| v.as_u64()),
        Some(876_543),
    );
    assert_eq!(
        modify_action["order"].get("c").and_then(|v| v.as_str()),
        Some(modify_cloid.as_str()),
    );
    assert_valid_cloid(&modify_cloid);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_http_modify_order_rejects_without_venue_id_or_cached_cloid() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let signer = create_test_trade_signer(addr).await;

    let result = signer
        .modify_order(
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            None,
            OrderSide::Sell,
            OrderType::Limit,
            Price::from("56800.0"),
            Quantity::from("0.0002"),
            None,
            true,
            true,
            TimeInForce::Gtc,
            Some(ClientOrderId::new("O-HTTP-MODIFY-NO-TARGET")),
        )
        .await;

    let error = result.expect_err("modify should reject without a safe target");

    assert!(
        error
            .to_string()
            .contains("venue_order_id or unique cached CLOID"),
        "error: {error}",
    );
    assert_eq!(*exchange_count.lock().await, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_trading_submit_order_sends_builder_and_cloid() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("O-WS-HIGH-LEVEL");
    ws_client
        .submit_order(
            &signer,
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            client_order_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.0001"),
            TimeInForce::Gtc,
            Some(Price::from("56730.0")),
            None,
            false,
            false,
        )
        .await
        .unwrap();

    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing WS action");
    let order = &action["orders"][0];
    let cloid = order
        .get("c")
        .and_then(|v| v.as_str())
        .expect("order should include cloid");

    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("order"));
    assert_eq!(
        action
            .get("builder")
            .and_then(|v| v.get("b"))
            .and_then(|v| v.as_str()),
        Some(NAUTILUS_BUILDER_ADDRESS),
    );
    assert_eq!(
        action
            .get("builder")
            .and_then(|v| v.get("f"))
            .and_then(|v| v.as_u64()),
        Some(0),
    );
    assert_valid_cloid(cloid);
    assert_eq!(
        signer
            .cached_client_order_id_cloid(&client_order_id)
            .expect("missing cached cloid")
            .to_hex(),
        cloid
    );

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_trading_submit_order_omits_builder_when_attribution_disabled() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut signer = create_test_trade_signer(addr).await;
    signer.set_include_builder_attribution(false);
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    ws_client
        .submit_order(
            &signer,
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            ClientOrderId::new("O-WS-ATTRIBUTION-OFF"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.0001"),
            TimeInForce::Gtc,
            Some(Price::from("56730.0")),
            None,
            false,
            false,
        )
        .await
        .unwrap();

    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing WS action");
    let order = &action["orders"][0];
    let cloid = order
        .get("c")
        .and_then(|v| v.as_str())
        .expect("order should include cloid");

    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("order"));
    assert!(action.get("builder").is_none());
    assert_valid_cloid(cloid);

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_trading_cancel_and_modify_send_expected_actions() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let cancel_coid = ClientOrderId::new("O-WS-CANCEL");
    let cancel_cloid = signer.get_or_generate_client_order_id_cloid(cancel_coid);
    ws_client
        .cancel_order(
            &signer,
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            Some(cancel_coid),
            None,
        )
        .await
        .unwrap();

    let cancel_action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing cancel action");
    let cancel_cloid_hex = cancel_cloid.to_hex();

    assert_eq!(
        cancel_action.get("type").and_then(|v| v.as_str()),
        Some("cancelByCloid"),
    );
    assert_eq!(
        cancel_action["cancels"][0]
            .get("asset")
            .and_then(|v| v.as_u64()),
        Some(0),
    );
    assert_eq!(
        cancel_action["cancels"][0]
            .get("cloid")
            .and_then(|v| v.as_str()),
        Some(cancel_cloid_hex.as_str()),
    );
    assert_valid_cloid(&cancel_cloid_hex);

    let modify_coid = ClientOrderId::new("O-WS-MODIFY");
    ws_client
        .modify_order(
            &signer,
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            Some(VenueOrderId::from("12345")),
            OrderSide::Sell,
            OrderType::Limit,
            Price::from("56800.0"),
            Quantity::from("0.0002"),
            None,
            true,
            true,
            TimeInForce::Gtc,
            Some(modify_coid),
        )
        .await
        .unwrap();

    let modify_action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing modify action");
    let modify_order = &modify_action["order"];
    let modify_cloid = signer
        .cached_client_order_id_cloid(&modify_coid)
        .expect("missing modify cloid")
        .to_hex();

    assert_eq!(
        modify_action.get("type").and_then(|v| v.as_str()),
        Some("modify"),
    );
    assert_eq!(
        modify_action.get("oid").and_then(|v| v.as_u64()),
        Some(12345)
    );
    assert_eq!(modify_order.get("a").and_then(|v| v.as_u64()), Some(0));
    assert_eq!(modify_order.get("b").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        modify_order.get("p").and_then(|v| v.as_str()),
        Some("56800")
    );
    assert_eq!(
        modify_order.get("s").and_then(|v| v.as_str()),
        Some("0.0002"),
    );
    assert_eq!(modify_order.get("r").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        modify_order.get("c").and_then(|v| v.as_str()),
        Some(modify_cloid.as_str()),
    );
    assert_valid_cloid(&modify_cloid);
    assert_eq!(
        ws_client.get_cloid_mapping(&Ustr::from(&modify_cloid)),
        Some(modify_coid),
    );

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_modify_order_uses_cached_cloid_target_without_venue_order_id() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let modify_coid = ClientOrderId::new("O-WS-MODIFY-CLOID-NO-VOI");
    let modify_cloid = signer
        .get_or_generate_client_order_id_cloid(modify_coid)
        .to_hex();
    ws_client
        .modify_order(
            &signer,
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
            None,
            OrderSide::Sell,
            OrderType::Limit,
            Price::from("56800.0"),
            Quantity::from("0.0002"),
            None,
            true,
            true,
            TimeInForce::Gtc,
            Some(modify_coid),
        )
        .await
        .unwrap();

    let modify_action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing modify action");

    assert_eq!(
        modify_action.get("type").and_then(|v| v.as_str()),
        Some("modify"),
    );
    assert_eq!(
        modify_action.get("oid").and_then(|v| v.as_str()),
        Some(modify_cloid.as_str()),
    );

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_keeps_valid_cancel_when_one_venue_id_is_invalid() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let valid_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-OK");
    let valid_cloid = signer.get_or_generate_client_order_id_cloid(valid_coid);
    let valid_cloid_hex = valid_cloid.to_hex();
    let invalid_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-BAD");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let results = ws_client
        .cancel_orders(
            &signer,
            &[
                (instrument_id, valid_coid, None),
                (
                    instrument_id,
                    invalid_coid,
                    Some(VenueOrderId::from("not-an-oid")),
                ),
            ],
        )
        .await
        .unwrap();

    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing cancel action");

    assert_eq!(
        results,
        vec![None, Some("Invalid venue order ID format".to_string())],
    );
    assert_eq!(
        action.get("type").and_then(|v| v.as_str()),
        Some("cancelByCloid"),
    );
    assert_eq!(action["cancels"].as_array().unwrap().len(), 1);
    assert_eq!(
        action["cancels"][0].get("cloid").and_then(|v| v.as_str()),
        Some(valid_cloid_hex.as_str()),
    );

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_keeps_valid_cancel_when_one_asset_index_is_missing() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let valid_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-ASSET-OK");
    let valid_cloid = signer.get_or_generate_client_order_id_cloid(valid_coid);
    let valid_cloid_hex = valid_cloid.to_hex();
    let missing_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-ASSET-MISSING");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let missing_instrument_id = InstrumentId::from("BAD-USD-PERP.HYPERLIQUID");

    let results = ws_client
        .cancel_orders(
            &signer,
            &[
                (instrument_id, valid_coid, None),
                (missing_instrument_id, missing_coid, None),
            ],
        )
        .await
        .unwrap();

    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing cancel action");

    assert_eq!(results.len(), 2);
    assert_eq!(results[0], None);
    assert!(
        results[1]
            .as_ref()
            .is_some_and(|reason| reason.contains("Asset index not found"))
    );
    assert_eq!(
        action.get("type").and_then(|v| v.as_str()),
        Some("cancelByCloid"),
    );
    assert_eq!(action["cancels"].as_array().unwrap().len(), 1);
    assert_eq!(
        action["cancels"][0].get("cloid").and_then(|v| v.as_str()),
        Some(valid_cloid_hex.as_str()),
    );

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_returns_err_on_post_failure() {
    let state = TestServerState::default();
    state.fail_next_exchange.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let coid = ClientOrderId::new("O-WS-BATCH-CANCEL-POST-FAIL");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let err = ws_client
        .cancel_orders(&signer, &[(instrument_id, coid, None)])
        .await
        .expect_err("post failure should stay an error");

    assert!(
        err.to_string().contains("503 Service Unavailable"),
        "unexpected error: {err}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_returns_per_item_errors_for_mixed_venue_statuses() {
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": [
                    "success",
                    {"error": "Order was never placed"}
                ]
            }
        }
    }));
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let first_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-MIXED-OK");
    let second_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-MIXED-ERR");
    let _ = signer.get_or_generate_client_order_id_cloid(first_coid);
    let _ = signer.get_or_generate_client_order_id_cloid(second_coid);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let results = ws_client
        .cancel_orders(
            &signer,
            &[
                (instrument_id, first_coid, None),
                (instrument_id, second_coid, None),
            ],
        )
        .await
        .unwrap();

    assert_eq!(results.len(), 2);
    assert_eq!(results[0], None);
    assert_eq!(results[1], Some("Order was never placed".to_string()));

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_returns_err_when_second_route_post_fails() {
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": [
                    {"error": "Order was never placed"}
                ]
            }
        }
    }));
    state.rate_limit_after.store(1, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let cloid_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-CLOID-ERR-FIRST");
    let oid_coid = ClientOrderId::new("O-WS-BATCH-CANCEL-OID-POST-FAIL");
    let _ = signer.get_or_generate_client_order_id_cloid(cloid_coid);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let err = ws_client
        .cancel_orders(
            &signer,
            &[
                (instrument_id, cloid_coid, None),
                (instrument_id, oid_coid, Some(VenueOrderId::from("177"))),
            ],
        )
        .await
        .expect_err("later post failure should stay an error");

    assert!(
        err.to_string().contains("Rate limited"),
        "unexpected error: {err}",
    );
    assert_eq!(*state.exchange_request_count.lock().await, 2);

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_sends_oid_route_when_cloid_route_is_rejected() {
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "err",
        "response": {
            "error": "cloid route rejected"
        }
    }));
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let cloid_coid = ClientOrderId::new("O-WS-BATCH-CLOID-FAIL");
    let oid_coid = ClientOrderId::new("O-WS-BATCH-OID-OK");
    let cloid = signer.get_or_generate_client_order_id_cloid(cloid_coid);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let results = ws_client
        .cancel_orders(
            &signer,
            &[
                (instrument_id, cloid_coid, None),
                (instrument_id, oid_coid, Some(VenueOrderId::from("177"))),
            ],
        )
        .await
        .unwrap();

    let request_count = *state.exchange_request_count.lock().await;
    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing cancel action");

    assert_eq!(request_count, 2);
    assert_eq!(results.len(), 2);
    assert!(
        results[0]
            .as_ref()
            .is_some_and(|reason| reason.contains("cloid route rejected"))
    );
    assert_eq!(results[1], None);
    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("cancel"));
    assert_eq!(
        signer
            .cached_client_order_id_cloid(&cloid_coid)
            .expect("missing cached cloid"),
        cloid,
    );

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_cancel_orders_sends_oid_route_when_cloid_status_count_mismatches() {
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": ["success"]
            }
        }
    }));
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.set_post_timeout(Duration::from_secs(15));
    ws_client.connect().await.unwrap();

    let cloid_coid_a = ClientOrderId::new("O-WS-BATCH-CLOID-SHORT-A");
    let cloid_coid_b = ClientOrderId::new("O-WS-BATCH-CLOID-SHORT-B");
    let oid_coid = ClientOrderId::new("O-WS-BATCH-OID-AFTER-SHORT");
    let _ = signer.get_or_generate_client_order_id_cloid(cloid_coid_a);
    let _ = signer.get_or_generate_client_order_id_cloid(cloid_coid_b);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let results = ws_client
        .cancel_orders(
            &signer,
            &[
                (instrument_id, cloid_coid_a, None),
                (instrument_id, cloid_coid_b, None),
                (instrument_id, oid_coid, Some(VenueOrderId::from("188"))),
            ],
        )
        .await
        .unwrap();

    let request_count = *state.exchange_request_count.lock().await;
    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing cancel action");

    assert_eq!(request_count, 2);
    assert_eq!(results.len(), 3);
    assert!(
        results[0]
            .as_ref()
            .is_some_and(|reason| reason.contains("returned 1 statuses for 2 cancels"))
    );
    assert!(
        results[1]
            .as_ref()
            .is_some_and(|reason| reason.contains("returned 1 statuses for 2 cancels"))
    );
    assert_eq!(results[2], None);
    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("cancel"));

    ws_client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_submit_orders_does_not_cache_cloids_when_later_order_fails_conversion() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let signer = create_test_trade_signer(addr).await;
    let ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );
    let valid_order = make_limit_order("O-WS-SUBMIT-LIST-OK");
    let invalid_order = make_limit_order_on_instrument(
        "O-WS-SUBMIT-LIST-BAD",
        InstrumentId::from("BAD-USD-PERP.HYPERLIQUID"),
    );

    let err = ws_client
        .submit_orders(&signer, &[&valid_order, &invalid_order])
        .await
        .expect_err("missing asset index should reject the list before posting");

    assert!(
        err.to_string()
            .contains("Asset index not found for symbol: BAD-USD-PERP")
    );
    assert!(
        signer
            .cached_client_order_id_cloid(&valid_order.client_order_id())
            .is_none()
    );
    assert!(
        signer
            .cached_client_order_id_cloid(&invalid_order.client_order_id())
            .is_none()
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ws_submit_orders_denies_quote_quantity() {
    // The raw WebSocket batch path converts each OrderAny directly, so a
    // quote-denominated quantity must fail locally before any conversion.
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let signer = create_test_trade_signer(addr).await;

    let ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );
    let quote_order =
        make_quote_quantity_limit_order("O-WS-SUBMIT-LIST-QUOTE", OrderSide::Buy, "100");

    let err = ws_client
        .submit_orders(&signer, &[&quote_order])
        .await
        .expect_err("quote-denominated order must be denied locally");

    assert_eq!(
        err.to_string(),
        "bad request: Quote-denominated quantity order O-WS-SUBMIT-LIST-QUOTE must submit \
         through the execution client for quote-to-base conversion"
    );
    assert!(
        signer
            .cached_client_order_id_cloid(&quote_order.client_order_id())
            .is_none()
    );
}

fn create_test_execution_client(
    addr: SocketAddr,
) -> (
    HyperliquidExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_from_config(create_test_exec_config(addr))
}

fn create_test_execution_client_from_config(
    config: HyperliquidExecutionClientConfig,
) -> (
    HyperliquidExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("HYPERLIQUID-001");
    let client_id = *HYPERLIQUID_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *HYPERLIQUID_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = HyperliquidExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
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

#[tokio::test]
async fn test_execution_schedule_cancel_arm_replace_clear() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);
    let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ms();

    for time in [Some(now + 60_000), Some(now + 120_000), None] {
        client.schedule_cancel(time).await.unwrap();

        let expected = match time {
            Some(time) => json!({"type": "scheduleCancel", "time": time}),
            None => json!({"type": "scheduleCancel"}),
        };

        assert_eq!(*state.last_exchange_action.lock().await, Some(expected));
    }

    assert_eq!(*state.exchange_request_count.lock().await, 3);
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn test_execution_schedule_cancel_rejection() {
    let state = TestServerState::default();
    state.reject_next_order.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let error = client.schedule_cancel(None).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("Order rejected: insufficient margin")
    );
    assert_eq!(*state.exchange_request_count.lock().await, 1);
}

#[rstest]
#[tokio::test]
async fn test_exec_client_creation() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert_eq!(client.client_id(), *HYPERLIQUID_CLIENT_ID);
    assert_eq!(client.venue(), *HYPERLIQUID_VENUE);
    assert_eq!(client.oms_type(), OmsType::Netting);
    assert!(!client.is_connected());
}

#[rstest]
#[case::disabled(0, 1)]
#[case::one_retry(1, 2)]
#[case::two_retries(2, 3)]
#[tokio::test]
async fn test_execution_info_retry_configuration(
    #[case] max_retries: u32,
    #[case] expected_attempts: usize,
) {
    let state = TestServerState::default();
    state
        .fail_frontend_open_orders_count
        .store(100, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.max_retries = max_retries;
    config.retry_delay_initial_ms = 0;
    config.retry_delay_max_ms = 0;
    let (client, _rx, _cache) = create_test_execution_client_from_config(config);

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

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();
    let requests = state.info_requests.lock().await;
    let attempts = requests
        .iter()
        .filter(|request| request["type"] == "frontendOpenOrders")
        .count();

    assert!(
        matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Http { status: 503, message }) if message == &json!({"error": "upstream unavailable"}).to_string(),
        ),
        "{error:?}"
    );
    assert_eq!(attempts, expected_attempts);
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_client_retries_connect_after_metadata_outage() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    state.reject_info_requests.store(true, Ordering::Relaxed);

    let error = client.connect().await.unwrap_err();
    assert!(format!("{error:#}").contains("no usable metadata"));
    assert!(!client.is_connected());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);

    state.reject_info_requests.store(false, Ordering::Relaxed);
    client.connect().await.unwrap();
    assert!(client.is_connected());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 1);
    client.disconnect().await.unwrap();
    let requests = state.info_requests.lock().await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["type"] == "allPerpMetas")
            .count(),
        2,
    );
}

#[rstest]
#[case::disconnect(false, 1, 1, 5)]
#[case::stop(true, 2, 2, 4)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_client_instruments_across_reconnect(
    #[case] stop: bool,
    #[case] requests_per_product: usize,
    #[case] price_precision: u8,
    #[case] size_precision: u8,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    if !stop {
        client.start().unwrap();
    }

    client.connect().await.unwrap();

    if stop {
        wait_until_async(
            || async { state.ws_subscriptions.lock().await.len() == 4 },
            Duration::from_secs(5),
        )
        .await;
        client.stop().unwrap();
        assert!(!client.is_connected());
    } else {
        client.disconnect().await.unwrap();
    }

    let mut meta = load_json("http_meta_perp_sample.json");
    meta["universe"][0]["szDecimals"] = json!(4);
    *state.all_perp_metas_response.lock().await = Some(json!([meta]));
    *state.frame_after_user_events_ack.lock().await = Some(json!({
        "channel": "user",
        "data": {"fills": [user_fill("BTC", 101)]},
    }));

    if stop {
        client.start().unwrap();
    }

    client.connect().await.unwrap();

    let fill = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.recv().await.unwrap() {
                break fill;
            }
        }
    })
    .await
    .expect("reconnected WebSocket must resolve fills with the current instrument precision");

    client.disconnect().await.unwrap();
    let requests = state.info_requests.lock().await;

    assert_eq!(
        fill.instrument_id,
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)
    );
    assert_eq!(fill.venue_order_id, VenueOrderId::from("101"));
    assert_eq!(fill.last_px, Price::from("100.0"));
    assert_eq!(fill.last_px.precision, price_precision);
    assert_eq!(fill.last_qty, Quantity::from("0.10000"));
    assert_eq!(fill.last_qty.precision, size_precision);

    for kind in ["allPerpMetas", "spotMeta", "outcomeMeta"] {
        assert_eq!(
            requests.iter().filter(|r| r["type"] == kind).count(),
            requests_per_product,
            "{kind}"
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_exec_client_connect_disconnect() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("hyperliquid-user-streams");
    let handle = registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).unwrap();

    assert!(client.is_connected());
    assert_eq!(change.client_id, *HYPERLIQUID_CLIENT_ID);
    assert_eq!(change.venue, Some(*HYPERLIQUID_VENUE));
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
    assert_eq!(change.client_id, *HYPERLIQUID_CLIENT_ID);
    assert_eq!(change.venue, Some(*HYPERLIQUID_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).is_none());
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(
        *state.scheduled_cancel_requests.lock().await,
        Vec::<Value>::new()
    );
}

#[rstest]
#[case::unknown(&["xyz", "zzz"], "zzz", HyperliquidProductType::Perp)]
#[case::wrong_case(&["flx"], "flx", HyperliquidProductType::Perp)]
#[case::reserved_default(&["default"], "default", HyperliquidProductType::Perp)]
#[case::spot_only(&["missing"], "missing", HyperliquidProductType::Spot)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_client_rejects_unlisted_perp_dex(
    #[case] dexes: &[&str],
    #[case] bad_dex: &str,
    #[case] product: HyperliquidProductType,
) {
    let state = TestServerState::default();
    *state.perp_dexs_response.lock().await =
        Some(json!([{"name": "default"}, {"name": "xyz"}, {"name": "Flx"}]));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(dexes.iter().map(|&dex| dex.to_owned()).collect());
    config.product_types = vec![product];
    config.scheduled_cancel_timeout_secs = Some(15);
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    let error = client.connect().await.unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Unknown Hyperliquid builder dex {bad_dex:?} in execution perp_dexes. Names are case-sensitive"
        ),
    );
    assert!(!client.is_connected());
    assert_eq!(
        *state.info_requests.lock().await,
        vec![json!({"type": "perpDexs"})]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::listed(Some([" xyz ", "Flx", "xyz"].as_slice()), [true, true, false], 1)]
#[case::empty(Some([].as_slice()), [false, false, false], 0)]
#[case::unset(None, [true, true, true], 0)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_client_connect_preserves_perp_dex_scope(
    #[case] dexes: Option<&[&str]>,
    #[case] covered: [bool; 3],
    #[case] dex_list_requests: usize,
) {
    let state = TestServerState::default();
    *state.perp_dexs_response.lock().await = Some(if dex_list_requests == 0 {
        json!({"invalid": true})
    } else {
        json!([null, {"name": "xyz"}, null, {"name": ""}, {"name": "Flx"}, {"name": "other"}])
    });

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = dexes.map(|dexes| dexes.iter().map(|&dex| dex.to_owned()).collect());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.connect().await.unwrap();

    assert!(client.is_connected());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 1);
    assert_eq!(
        state
            .info_requests
            .lock()
            .await
            .iter()
            .filter(|r| r["type"] == "perpDexs")
            .count(),
        dex_list_requests,
    );
    assert!(client.supports_order_status_query(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)));

    for (symbol, covered) in ["xyz:ONE", "Flx:TEST", "other:ONE"]
        .into_iter()
        .zip(covered)
    {
        let id = InstrumentId::from(format!("{symbol}-USD-PERP.HYPERLIQUID").as_str());
        assert_eq!(client.supports_order_status_query(id), covered, "{symbol}");
        assert_eq!(
            client.provides_bulk_position_coverage(id),
            covered,
            "{symbol}"
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::http_error(true, json!([null, {"name": "xyz"}]))]
#[case::invalid_response(false, json!({"invalid": true}))]
#[case::missing_default(false, json!([]))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_client_retries_connect_after_perp_dex_list_failure(
    #[case] reject_info: bool,
    #[case] dex_response: Value,
) {
    let state = TestServerState::default();
    *state.perp_dexs_response.lock().await = Some(dex_response.clone());
    state
        .reject_info_requests
        .store(reject_info, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(vec!["xyz".to_owned()]);
    config.scheduled_cancel_timeout_secs = Some(15);
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    let error = client.connect().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Failed to validate Hyperliquid execution perp_dexes using perpDexs",
    );

    if reject_info {
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Http { status: 400, message }) if message == "perpDexs request failed"
        ));
    } else if dex_response == json!([]) {
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Decode(reason)) if reason == "perpDexs response lacks the default dex slot"
        ));
    } else {
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Decode(reason)) if reason == "invalid perpDexs response"
        ));
    }

    assert!(!client.is_connected());
    assert_eq!(
        *state.info_requests.lock().await,
        vec![json!({"type": "perpDexs"})]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);

    state.reject_info_requests.store(false, Ordering::Relaxed);
    *state.perp_dexs_response.lock().await = Some(json!([null, {"name": "xyz"}]));
    client.connect().await.unwrap();

    assert!(client.is_connected());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 1);
    assert_eq!(*state.exchange_request_count.lock().await, 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::disconnect(false)]
#[case::stop(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_client_revalidates_perp_dexes_on_new_session(#[case] stop: bool) {
    let state = TestServerState::default();
    *state.perp_dexs_response.lock().await = Some(json!([null, {"name": "xyz"}]));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(vec!["xyz".to_owned()]);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) =
        registry.scope(|| create_test_execution_client_from_config(config));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    let endpoint = Ustr::from("hyperliquid-user-streams");

    client.connect().await.unwrap();
    *state.perp_dexs_response.lock().await = Some(json!([null]));
    client.connect().await.unwrap();
    assert!(registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).is_some());
    wait_until_async(
        || async { state.stream_frames.receiver_count() == 1 },
        Duration::from_secs(5),
    )
    .await;

    if stop {
        client.stop().unwrap();
    } else {
        client.disconnect().await.unwrap();
    }

    let error = client.connect().await.unwrap_err();
    wait_until_async(
        || async { state.stream_frames.receiver_count() == 0 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        error.to_string(),
        "Unknown Hyperliquid builder dex \"xyz\" in execution perp_dexes. Names are case-sensitive",
    );
    assert!(!client.is_connected());
    assert!(registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).is_none());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 1);
    assert_eq!(
        state
            .info_requests
            .lock()
            .await
            .iter()
            .filter(|r| r["type"] == "perpDexs")
            .count(),
        2,
    );
}

#[rstest]
#[case::rejected(false)]
#[case::transport_error(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_startup_failure_and_retry(#[case] transport_error: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    state
        .reject_next_order
        .store(!transport_error, Ordering::Relaxed);
    state
        .fail_next_exchange
        .store(transport_error, Ordering::Relaxed);
    let mut config = create_test_exec_config(addr);
    config.scheduled_cancel_timeout_secs = Some(15);
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    let error = client.connect().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "failed to arm Hyperliquid scheduled cancellation"
    );
    assert!(!client.is_connected());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    client.connect().await.unwrap();
    assert!(client.is_connected());
    client.disconnect().await.unwrap();

    let requests = state.scheduled_cancel_requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request["action"]["time"].is_u64())
    );
    assert_eq!(*state.exchange_request_count.lock().await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_startup_request_timeout() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    state.pause_next_exchange.store(true, Ordering::Relaxed);
    let mut config = create_test_exec_config(addr);
    config.scheduled_cancel_timeout_secs = Some(15);
    let (mut client, _rx, _cache) = create_test_execution_client_from_config(config);

    let error = client.connect().await.unwrap_err();
    state.pause_release.notify_one();

    assert_eq!(
        error.to_string(),
        "failed to arm Hyperliquid scheduled cancellation"
    );
    assert_eq!(error.root_cause().to_string(), "deadline has elapsed");
    assert!(!client.is_connected());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
    assert_eq!(*state.exchange_request_count.lock().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_stays_armed_after_websocket_disconnect() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let mut config = create_test_exec_config(addr);
    config.scheduled_cancel_timeout_secs = Some(15);
    let (mut client, _rx, cache) =
        registry.scope(|| create_test_execution_client_from_config(config));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    let connected = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(connected) = connected;
    assert_eq!(connected.state, SocketState::Connected);
    state.reject_ws_connections.store(true, Ordering::Relaxed);
    let handle = registry
        .handle(
            *HYPERLIQUID_CLIENT_ID,
            Ustr::from("hyperliquid-user-streams"),
        )
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let disconnected = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(disconnected) = disconnected;
    assert_eq!(disconnected.state, SocketState::Disconnected);

    client.disconnect().await.unwrap();

    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 1);
    assert_eq!(state.scheduled_cancel_requests.lock().await.len(), 1);
    assert_eq!(*state.exchange_request_count.lock().await, 1);
}

#[rstest]
#[case::disconnect(false)]
#[case::stop(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_arms_once_and_preserves_deadline_on_shutdown(#[case] stop: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.scheduled_cancel_timeout_secs = Some(15);
    let vault = "0x1111111111111111111111111111111111111111";
    config.vault_address = Some(vault.to_string());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();

    let before = get_atomic_clock_realtime().get_time_ms();
    client.connect().await.unwrap();
    let after = get_atomic_clock_realtime().get_time_ms();
    client.connect().await.unwrap();
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    if stop {
        client.stop().unwrap();
    } else {
        client.disconnect().await.unwrap();
    }

    let requests = state.scheduled_cancel_requests.lock().await.clone();
    assert!(!client.is_connected());
    assert_eq!(requests.len(), 1);
    assert_eq!(*state.exchange_request_count.lock().await, 1);
    let request = &requests[0];
    let deadline = request["action"]["time"].as_u64().unwrap();
    assert!((before + 15_000..=after + 15_000).contains(&deadline));
    assert_eq!(
        request["action"],
        json!({"type": "scheduleCancel", "time": deadline})
    );
    assert_eq!(request["vaultAddress"], vault);
    assert!(request["nonce"].is_u64());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_reconnect_rearms_once() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.scheduled_cancel_timeout_secs = Some(15);
    let vault = "0x1111111111111111111111111111111111111111";
    config.vault_address = Some(vault.to_string());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();
    client.connect().await.unwrap();
    assert_eq!(*state.exchange_request_count.lock().await, 2);

    wait_until_async(
        || async { state.scheduled_cancel_requests.lock().await.len() >= 3 },
        Duration::from_secs(8),
    )
    .await;
    client.disconnect().await.unwrap();

    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 2);
    let requests = state.scheduled_cancel_requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(*state.exchange_request_count.lock().await, 3);

    for request in requests.iter() {
        let deadline = request["action"]["time"].as_u64().unwrap();
        assert_eq!(
            request["action"],
            json!({"type": "scheduleCancel", "time": deadline})
        );
        assert_eq!(request["vaultAddress"], vault);
    }

    assert!(
        requests[2]["action"]["time"].as_u64().unwrap()
            > requests[1]["action"]["time"].as_u64().unwrap()
    );
    assert!(requests[2]["nonce"].as_u64().unwrap() > requests[1]["nonce"].as_u64().unwrap());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_processes_live_fill_and_order_during_initial_history_read() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-LIVE").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (mut accepted, live) = partial_cancel_and_fill(order.client_order_id(), ts_ms);
    accepted["order"]["sz"] = json!("0.0001");
    accepted["status"] = json!("open");
    state
        .stream_frames
        .send(order_updates_frame(&[
            accepted,
            external_canceled_order(997, ts_ms),
        ]))
        .unwrap();
    let bound = recv_order_report(&mut rx, "997").await;
    assert!(matches!(bound.as_slice(), [OrderEventAny::Accepted(_)]));
    let mut missed = live.clone();
    missed["tid"] = json!(12344);
    missed["time"] = json!(ts_ms - 1);
    *state.user_fills_response.lock().await = Some(json!([missed, live]));
    *state.historical_orders_response.lock().await =
        Some(json!([external_canceled_order(999, ts_ms + 1)]));

    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();

    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [live]}}))
        .unwrap();
    state
        .stream_frames
        .send(order_updates_frame(&[external_canceled_order(998, ts_ms)]))
        .unwrap();

    let streamed =
        tokio::time::timeout(Duration::from_secs(3), recv_order_report(&mut rx, "998")).await;
    state.info_release.notify_one();
    let streamed = streamed.expect("live updates waited for the initial userFills response");
    let recovered = recv_order_report(&mut rx, "999").await;
    let [OrderEventAny::Filled(first)] = streamed.as_slice() else {
        panic!("expected the live fill before recovery: {streamed:?}");
    };
    let [OrderEventAny::Filled(second)] = recovered.as_slice() else {
        panic!("expected only the missed fill during recovery: {recovered:?}");
    };
    let trade_id = |time| {
        make_fill_trade_id(
            &format!("0x{:064x}", 12345),
            12345,
            rust_decimal_macros::dec!(56730.0),
            rust_decimal_macros::dec!(0.00004),
            time,
            rust_decimal_macros::dec!(0),
        )
    };
    assert_eq!(first.client_order_id, order.client_order_id());
    assert_eq!(first.trade_id, trade_id(ts_ms));
    assert_eq!(second.client_order_id, order.client_order_id());
    assert_eq!(second.trade_id, trade_id(ts_ms - 1));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::fill_completes_parked_cancel(false)]
#[case::modify_fails(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_cancel_released_during_initial_read_keeps_replacement(
    #[case] modify_fails: bool,
) {
    // The old leg's cancel is already waiting for its fill or modify when the socket drops, and
    // only history holds the replacement, so releasing that cancel early would close a live order.
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-RELEASE").await;
    let cid = order.client_order_id();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (mut canceled, fill) = partial_cancel_and_fill(cid, ts_ms);
    let old_leg = VenueOrderId::from("12345");
    let modify = modify_fails.then(|| {
        canceled["order"]["sz"] = json!("0.0001");
        client
            .ws_dispatch_state()
            .mark_pending_modify(cid, old_leg, Quantity::from("0.0001"), None)
    });
    let mut accepted = canceled.clone();
    accepted["status"] = json!("open");
    let mut replacement = accepted.clone();
    replacement["order"]["oid"] = json!(12346);
    replacement["order"]["timestamp"] = json!(ts_ms + 1);
    replacement["statusTimestamp"] = json!(ts_ms + 1);
    state
        .stream_frames
        .send(order_updates_frame(&[
            accepted,
            canceled.clone(),
            external_canceled_order(997, ts_ms),
        ]))
        .unwrap();
    let bound = recv_order_report(&mut rx, "997").await;
    assert!(matches!(bound.as_slice(), [OrderEventAny::Accepted(_)]));
    *state.historical_orders_response.lock().await = Some(json!([
        canceled,
        replacement,
        external_canceled_order(999, ts_ms + 2),
    ]));
    *state.user_fills_response.lock().await = Some(json!([]));

    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();

    if let Some(generation) = modify {
        client
            .ws_dispatch_state()
            .clear_modify_generation(&cid, generation);
    } else {
        state
            .stream_frames
            .send(json!({"channel": "user", "data": {"fills": [fill]}}))
            .unwrap();
    }
    state
        .stream_frames
        .send(order_updates_frame(&[external_canceled_order(998, ts_ms)]))
        .unwrap();
    let streamed = recv_order_report(&mut rx, "998").await;
    state.info_release.notify_one();
    let recovered = recv_order_report(&mut rx, "999").await;
    // The held fill and the cancel it releases go right after history, ahead of this marker
    state
        .stream_frames
        .send(order_updates_frame(&[external_canceled_order(
            1000,
            ts_ms + 3,
        )]))
        .unwrap();
    let released = recv_order_report(&mut rx, "1000").await;

    assert!(streamed.is_empty(), "unexpected events: {streamed:?}");
    let [OrderEventAny::Updated(updated)] = recovered.as_slice() else {
        panic!("expected only the replacement: {recovered:?}");
    };
    assert_eq!(updated.venue_order_id, Some(VenueOrderId::from("12346")));

    if modify_fails {
        assert!(released.is_empty(), "unexpected events: {released:?}");
    } else {
        assert!(
            matches!(released.as_slice(), [OrderEventAny::Filled(_)]),
            "unexpected events: {released:?}"
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::newer_read_replayed(false)]
#[case::newer_read_fails(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_older_follow_up_waits_for_newer_initial_read(
    #[case] newer_read_fails: bool,
) {
    // Only the older follow-up recovers the fill. When the newer read succeeds, that follow-up also
    // shows the old leg's cancel without its replacement.
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-OLDER").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (mut canceled, fill) = partial_cancel_and_fill(order.client_order_id(), ts_ms);
    canceled["order"]["sz"] = json!("0.0001");
    let mut accepted = canceled.clone();
    accepted["status"] = json!("open");
    let mut replacement = accepted.clone();
    replacement["order"]["oid"] = json!(12346);
    replacement["order"]["timestamp"] = json!(ts_ms + 1);
    replacement["statusTimestamp"] = json!(ts_ms + 1);
    *state.user_fills_response.lock().await = Some(json!([]));
    *state.historical_orders_response.lock().await =
        Some(json!([accepted, external_canceled_order(997, ts_ms + 1)]));
    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();

    // Arm the follow-up pause before letting the initial read finish
    let mut older_orders = vec![external_canceled_order(998, ts_ms + 1)];

    if !newer_read_fails {
        older_orders.push(canceled.clone());
    }
    *state.historical_orders_response.lock().await = Some(json!(older_orders));
    state.pause_next_user_fills.store(true, Ordering::Release);
    state.info_release.notify_one();
    let bound = recv_order_report(&mut rx, "997").await;
    assert!(matches!(bound.as_slice(), [OrderEventAny::Accepted(_)]));

    *state.user_fills_response.lock().await = Some(json!([fill]));
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();
    *state.historical_orders_response.lock().await = Some(json!([
        canceled,
        replacement,
        external_canceled_order(999, ts_ms + 2),
    ]));
    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();

    // Each read task holds the dispatch state until it has handed its history to the stream loop,
    // so the older follow-up is queued ahead of the newer read once its reference is gone.
    let holders = Arc::strong_count(client.ws_dispatch_state());
    state.info_release.notify_one();
    wait_until_async(
        || async { Arc::strong_count(client.ws_dispatch_state()) < holders },
        Duration::from_secs(10),
    )
    .await;
    state
        .fail_user_fills_count
        .store(usize::from(newer_read_fails), Ordering::Release);

    if !newer_read_fails {
        // The older follow-up's fill has rolled out of the history the newer read returns
        *state.user_fills_response.lock().await = Some(json!([]));
    }
    state.info_release.notify_one();

    if newer_read_fails {
        let recovered = recv_order_report(&mut rx, "998").await;
        assert!(
            matches!(recovered.as_slice(), [OrderEventAny::Filled(_)]),
            "expected only the missed fill: {recovered:?}"
        );
    } else {
        let recovered = recv_order_report(&mut rx, "999").await;
        let [OrderEventAny::Updated(updated)] = recovered.as_slice() else {
            panic!("expected only the replacement: {recovered:?}");
        };
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::from("12346")));
        // The older follow-up replays next, and its old-leg cancel leaves the replacement open
        let recovered = recv_order_report(&mut rx, "998").await;
        assert!(
            matches!(recovered.as_slice(), [OrderEventAny::Filled(_)]),
            "expected only the older follow-up's fill: {recovered:?}"
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_disconnect_before_queued_reconnect_reads_history_ahead_of_old_leg_cancel() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-CLOSING").await;
    let cid = order.client_order_id();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (mut canceled, _) = partial_cancel_and_fill(cid, ts_ms);
    canceled["order"]["sz"] = json!("0.0001");
    let mut accepted = canceled.clone();
    accepted["status"] = json!("open");
    let mut replacement = accepted.clone();
    replacement["order"]["oid"] = json!(12346);
    replacement["order"]["timestamp"] = json!(ts_ms + 1);
    replacement["statusTimestamp"] = json!(ts_ms + 1);
    *state.historical_orders_response.lock().await = Some(json!([canceled.clone(), replacement]));
    *state.user_fills_response.lock().await = Some(json!([]));
    *state.frame_after_user_events_ack.lock().await = Some(order_updates_frame(&[canceled]));
    let dispatch_state = Arc::clone(client.ws_dispatch_state());

    // Locking the order stalls the stream loop on its acceptance, ahead of the reconnect
    let stalled = dispatch_state.order_contexts.get_mut(&cid).unwrap();
    state
        .stream_frames
        .send(order_updates_frame(&[
            external_canceled_order(997, ts_ms),
            accepted,
        ]))
        .unwrap();
    recv_order_report(&mut rx, "997").await;
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || async { state.frame_after_user_events_ack.lock().await.is_none() },
        Duration::from_secs(10),
    )
    .await;
    // A reply on the new connection follows everything the venue streamed before it
    let other = (0..)
        .map(|i| ClientOrderId::from(format!("O-BARRIER-{i}")))
        .find(|id| !dispatch_state.order_contexts.try_get(id).is_locked())
        .unwrap();
    submit_resting_limit_order(&client, &mut rx, &cache, other.as_str()).await;

    {
        let mut disconnect = std::pin::pin!(client.disconnect());
        // The first poll closes task admission
        assert!(futures_util::poll!(disconnect.as_mut()).is_pending());
        drop(stalled);
        disconnect.await.unwrap();
    }

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) if event.client_order_id() == cid => Some(event),
            _ => None,
        })
        .collect();
    let [OrderEventAny::Accepted(_), OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("expected only the replacement after the acceptance: {events:?}");
    };
    assert_eq!(updated.venue_order_id, Some(VenueOrderId::from("12346")));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_disconnect_during_initial_read_delivers_held_reports() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-DRAIN").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (mut canceled, _) = partial_cancel_and_fill(order.client_order_id(), ts_ms);
    canceled["order"]["sz"] = json!("0.0001");

    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();
    state
        .stream_frames
        .send(order_updates_frame(&[
            canceled,
            external_canceled_order(998, ts_ms),
        ]))
        .unwrap();
    let streamed = recv_order_report(&mut rx, "998").await;
    assert!(streamed.is_empty(), "unexpected events: {streamed:?}");

    let (disconnected, ()) = tokio::join!(client.disconnect(), async {
        wait_until_async(
            || async { state.stream_frames.receiver_count() == 0 },
            Duration::from_secs(5),
        )
        .await;
        state.info_release.notify_one();
    });
    disconnected.unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();
    assert!(
        matches!(
            events.as_slice(),
            [OrderEventAny::Accepted(_), OrderEventAny::Canceled(_)]
        ),
        "unexpected events: {events:?}"
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_replays_order_events_missed_while_disconnected() {
    // The venue accepts, partially fills, and cancels the order while the socket
    // is down; resubscribing replays nothing, so only the REST history holds them.
    let state = TestServerState::default();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let info_requests = state.info_requests.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-001").await;

    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.00004");
    fill["time"] = json!(ts_ms + 1);
    fill["cloid"] = json!(cloid);
    let mut canceled_order = historical_order("BTC", 12345);
    canceled_order["order"]["sz"] = json!("0.00006");
    canceled_order["order"]["origSz"] = json!("0.0001");
    canceled_order["order"]["cloid"] = json!(cloid);
    canceled_order["status"] = json!("canceled");
    canceled_order["statusTimestamp"] = json!(ts_ms + 2);
    *user_fills.lock().await = Some(json!([fill]));
    *historical_orders.lock().await = Some(json!([canceled_order]));

    request_user_streams_reconnect(&registry).await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(filled),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    let venue_order_id = VenueOrderId::from("12345");
    let trade_id = make_fill_trade_id(
        &format!("0x{:064x}", 12345),
        12345,
        rust_decimal_macros::dec!(56730.0),
        rust_decimal_macros::dec!(0.00004),
        ts_ms + 1,
        rust_decimal_macros::dec!(0),
    );
    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(accepted.venue_order_id, venue_order_id);
    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.venue_order_id, venue_order_id);
    assert_eq!(filled.trade_id, trade_id);
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.00004)
    );
    assert_eq!(
        filled.last_px.as_decimal(),
        rust_decimal_macros::dec!(56730.0)
    );
    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(canceled.venue_order_id, Some(venue_order_id));

    // Orders read first, so every fill behind a recovered terminal status is in the fill read
    assert_eq!(
        history_reads(&info_requests).await,
        vec!["historicalOrders", "userFills"]
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_replayed_parent_fill_submits_staged_bracket_children() {
    // A parent fill missed while the socket is down still releases the staged
    // take-profit and stop-loss that protect the new position.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, cid_p, cid_tp, cid_sl) = add_normal_tpsl_bracket(&cache);
    client.submit_order_list(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let mut fill = user_fill("ETH", 12345);
    fill["px"] = json!("3000.0");
    fill["sz"] = json!("1.0");
    fill["time"] = json!(get_atomic_clock_realtime().get_time_ns().as_millis());
    fill["cloid"] = json!(Cloid::from_client_order_id(cid_p).to_hex());
    *user_fills.lock().await = Some(json!([fill]));

    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|action| action["orders"].as_array().map(Vec::len))
                    == Some(2)
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let action = last_action.lock().await.clone().unwrap();
    let wire_cloids: Vec<&str> = action["orders"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|order| order["c"].as_str())
        .collect();

    assert_eq!(action["grouping"], "na");
    assert_eq!(
        wire_cloids,
        vec![
            Cloid::from_client_order_id(cid_tp).to_hex(),
            Cloid::from_client_order_id(cid_sl).to_hex(),
        ],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_reads_history_after_subscription_wait_times_out() {
    // Unacknowledged resubscriptions hold the history read until the confirmation
    // timeout, after which the missed fill is still recovered.
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-002").await;

    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.0001");
    fill["time"] = json!(get_atomic_clock_realtime().get_time_ns().as_millis());
    fill["cloid"] = json!(Cloid::from_client_order_id(order.client_order_id()).to_hex());
    *state.user_fills_response.lock().await = Some(json!([fill]));
    wait_until_async(
        || async { state.ws_subscriptions.lock().await.len() == 4 },
        Duration::from_secs(5),
    )
    .await;
    state.ack_subscriptions.store(false, Ordering::Relaxed);
    state.pause_next_user_fills.store(true, Ordering::Release);

    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || async { state.ws_subscriptions.lock().await.len() == 8 },
        Duration::from_secs(5),
    )
    .await;
    // The confirmation deadline gates history, while the resumed stream can already deliver
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    state
        .stream_frames
        .send(order_updates_frame(&[external_canceled_order(998, ts_ms)]))
        .unwrap();
    let events = tokio::time::timeout(Duration::from_secs(3), recv_order_report(&mut rx, "998"))
        .await
        .expect("live update waited for subscription confirmations");
    assert!(events.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
            .await
            .is_err(),
        "history read began before the subscription confirmation deadline"
    );
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .expect("subscription confirmation timeout did not start the history read");
    state.info_release.notify_one();
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Filled(_))).await;

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(filled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.0001)
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::follow_up(1, false)]
#[case::later_reconnect(2, false)]
#[case::historical_orders(2, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_recovers_after_failed_history_read(
    #[case] failed_reads: usize,
    #[case] fail_orders: bool,
) {
    let state = TestServerState::default();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let failures = if fail_orders {
        state.fail_historical_orders_count.clone()
    } else {
        state.fail_user_fills_count.clone()
    };

    let stream_frames = state.stream_frames.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-003").await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.00005");
    fill["time"] = json!(ts_ms);
    fill["cloid"] = json!(cloid);
    let mut canceled = historical_order("BTC", 12345);
    canceled["order"]["limitPx"] = json!("56730.0");
    canceled["order"]["origSz"] = json!("0.0001");
    canceled["order"]["sz"] = json!("0.00005");
    canceled["order"]["timestamp"] = json!(ts_ms - 1);
    canceled["order"]["cloid"] = json!(cloid);
    canceled["status"] = json!("canceled");
    canceled["statusTimestamp"] = json!(ts_ms + 1);
    *user_fills.lock().await = Some(json!([fill]));
    *historical_orders.lock().await = Some(json!([canceled.clone()]));
    failures.store(failed_reads, Ordering::Relaxed);

    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || {
            let failures = failures.clone();
            async move { failures.load(Ordering::Relaxed) == failed_reads - 1 }
        },
        Duration::from_secs(10),
    )
    .await;

    // A later stream report advances the cursor beyond the recovery margin
    stream_frames
        .send(order_updates_frame(&[external_canceled_order(
            998,
            ts_ms + 60_000,
        )]))
        .unwrap();
    let before_recovery = recv_order_report(&mut rx, "998").await;

    if failed_reads == 2 {
        wait_until_async(
            || {
                let failures = failures.clone();
                async move { failures.load(Ordering::Relaxed) == 0 }
            },
            Duration::from_secs(10),
        )
        .await;

        request_user_streams_reconnect(&registry).await;
    }

    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    // The newest report in the next recovery's history bounds the duplicate check
    *historical_orders.lock().await = Some(json!([
        canceled,
        external_canceled_order(999, ts_ms + 60_001),
    ]));
    request_user_streams_reconnect(&registry).await;
    let replayed = recv_order_report(&mut rx, "999").await;

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(filled),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    assert_eq!(before_recovery, vec![]);
    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.00005)
    );
    assert_eq!(
        filled.last_px.as_decimal(),
        rust_decimal_macros::dec!(56730)
    );
    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(canceled.venue_order_id, Some(VenueOrderId::from("12345")));
    assert_eq!(replayed, vec![]);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_follow_up_recovers_retained_window_after_lagging_initial_read() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-RETAINED").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();

    *state.historical_orders_response.lock().await =
        Some(json!([external_canceled_order(996, ts_ms)]));
    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();

    // Arm the follow-up pause before letting the empty initial read succeed
    state.pause_next_user_fills.store(true, Ordering::Release);
    state.info_release.notify_one();
    let initial = recv_order_report(&mut rx, "996").await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();
    state.fail_user_fills_count.store(2, Ordering::Relaxed);
    state.info_release.notify_one();
    wait_until_async(
        || async { state.fail_user_fills_count.load(Ordering::Relaxed) == 1 },
        Duration::from_secs(10),
    )
    .await;

    state
        .stream_frames
        .send(order_updates_frame(&[external_canceled_order(
            998,
            ts_ms + 60_000,
        )]))
        .unwrap();
    let before_recovery = recv_order_report(&mut rx, "998").await;
    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.0001");
    fill["time"] = json!(ts_ms);
    fill["cloid"] = json!(Cloid::from_client_order_id(order.client_order_id()).to_hex());
    *state.user_fills_response.lock().await = Some(json!([fill]));

    // The reused window must survive another initial failure and reach its follow-up
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || async { state.fail_user_fills_count.load(Ordering::Relaxed) == 0 },
        Duration::from_secs(10),
    )
    .await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Filled(_))).await;
    *state.historical_orders_response.lock().await =
        Some(json!([external_canceled_order(999, ts_ms + 60_001)]));
    request_user_streams_reconnect(&registry).await;
    let replayed = recv_order_report(&mut rx, "999").await;

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(filled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    assert_eq!(initial, vec![]);
    assert_eq!(before_recovery, vec![]);
    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.0001)
    );
    assert_eq!(
        filled.last_px.as_decimal(),
        rust_decimal_macros::dec!(56730)
    );
    assert_eq!(replayed, vec![]);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_overdue_partial_entry_cancel_submits_staged_exits() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, parent_id, take_profit_id, stop_loss_id) = add_normal_tpsl_bracket(&cache);
    client.submit_order_list(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut canceled = historical_order("ETH", 12345);
    canceled["order"]["limitPx"] = json!("3000.0");
    canceled["order"]["origSz"] = json!("1.0");
    canceled["order"]["sz"] = json!("0.60");
    canceled["order"]["cloid"] = json!(Cloid::from_client_order_id(parent_id).to_hex());
    canceled["statusTimestamp"] = json!(ts_ms);
    state
        .stream_frames
        .send(order_updates_frame(&[canceled]))
        .unwrap();

    let events = recv_order_events_until(&mut rx, |event| {
        matches!(event, OrderEventAny::Canceled(cancel) if cancel.client_order_id == parent_id)
    })
    .await;
    let [
        OrderEventAny::Submitted(submitted),
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("expected parent submission, acceptance, and fallback cancellation: {events:?}");
    };

    wait_until_async(
        || async { *state.exchange_request_count.lock().await == 2 },
        Duration::from_secs(5),
    )
    .await;
    let action = state.last_exchange_action.lock().await.clone().unwrap();
    let orders = action["orders"].as_array().unwrap();
    let exits: Vec<_> = orders
        .iter()
        .map(|order| (&order["c"], &order["r"]))
        .collect();
    assert_eq!(submitted.client_order_id, parent_id);
    assert_eq!(accepted.client_order_id, parent_id);
    assert_eq!(
        canceled.reason,
        Some(Ustr::from("Unfilled remainder canceled"))
    );
    assert_eq!(
        exits,
        vec![
            (
                &json!(Cloid::from_client_order_id(take_profit_id).to_hex()),
                &json!(true)
            ),
            (
                &json!(Cloid::from_client_order_id(stop_loss_id).to_hex()),
                &json!(true)
            ),
        ],
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::empty_initial_read(false)]
#[case::failed_initial_read(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_follow_up_fill_precedes_resumed_partial_cancel(
    #[case] initial_read_fails: bool,
) {
    // A partial cancel streamed after a reconnect waits for the follow-up read, even when that
    // read outlasts the pending-cancel timeout.
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-PARTIAL").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (canceled, fill) = partial_cancel_and_fill(order.client_order_id(), ts_ms);

    *state.frame_after_user_events_ack.lock().await = Some(order_updates_frame(&[
        canceled,
        external_canceled_order(998, ts_ms),
    ]));
    // A failed initial read releases the held cancel just as an empty one does
    state
        .fail_user_fills_count
        .store(usize::from(initial_read_fails), Ordering::Relaxed);
    state.pause_next_user_fills.store(true, Ordering::Release);
    request_user_streams_reconnect(&registry).await;
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();

    // Arm the follow-up pause before letting the initial read finish
    state.pause_next_user_fills.store(true, Ordering::Release);
    // The order's cancel waits for the initial read, the untracked marker does not
    let during_read = recv_order_report(&mut rx, "998").await;
    assert_eq!(during_read, vec![]);
    state.info_release.notify_one();
    let parked =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;

    let [OrderEventAny::Accepted(accepted)] = parked.as_slice() else {
        panic!("expected acceptance when the cancel was parked: {parked:?}");
    };

    assert_eq!(accepted.client_order_id, order.client_order_id());
    let (follow_up, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(10), state.info_started.notified()),
        assert_partial_cancel_stays_parked(&mut rx),
    );
    follow_up.expect("the follow-up history request did not arrive");
    *state.user_fills_response.lock().await = Some(json!([fill]));
    state.info_release.notify_one();
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    let [
        OrderEventAny::Filled(filled),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("expected the fill before the cancel: {events:?}");
    };
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.00004)
    );
    assert_eq!(canceled.client_order_id, order.client_order_id());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_partial_cancel_waits_out_stream_outage() {
    // A partial cancel waits while the stream is down, so reconnect recovery replays its fill first
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-OUTAGE-PARTIAL").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (mut canceled, mut fill) = partial_cancel_and_fill(order.client_order_id(), ts_ms);
    canceled["order"]["timestamp"] = json!(ts_ms - 120_000);
    fill["time"] = json!(ts_ms - 60_000);

    state
        .stream_frames
        .send(order_updates_frame(&[
            canceled,
            external_canceled_order(998, ts_ms),
        ]))
        .unwrap();
    let parked = recv_order_report(&mut rx, "998").await;
    state.reject_ws_connections.store(true, Ordering::Relaxed);
    request_user_streams_reconnect(&registry).await;
    assert_partial_cancel_stays_parked(&mut rx).await;
    let mut unrelated = user_fill("BTC", 888);
    unrelated["time"] = json!(ts_ms - 60_001);
    *state.user_fills_response.lock().await = Some(json!([unrelated, fill]));
    state.reject_ws_connections.store(false, Ordering::Relaxed);
    let events = tokio::time::timeout(Duration::from_secs(15), async {
        let mut events = Vec::new();

        loop {
            match rx.recv().await.unwrap() {
                ExecutionEvent::Order(event) => {
                    let canceled = matches!(event, OrderEventAny::Canceled(_));
                    events.push(event);
                    if canceled {
                        break events;
                    }
                }
                ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                    panic!("unexpected unrelated fill in the recovery window: {fill:?}");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected the fill and cancel after reconnect");

    let [OrderEventAny::Filled(filled), OrderEventAny::Canceled(_)] = events.as_slice() else {
        panic!("expected the fill before the cancel: {events:?}");
    };
    let [OrderEventAny::Accepted(accepted)] = parked.as_slice() else {
        panic!("expected acceptance when the cancel was parked: {parked:?}");
    };
    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(accepted.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.00004)
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_explicit_reconnect_recovers_parked_cancel_fill(#[case] orders_unavailable: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-EXPLICIT-RECONNECT").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (canceled, mut fill) = partial_cancel_and_fill(order.client_order_id(), ts_ms);
    state
        .stream_frames
        .send(order_updates_frame(&[
            canceled,
            external_canceled_order(998, ts_ms),
        ]))
        .unwrap();
    let before_disconnect = recv_order_report(&mut rx, "998").await;
    client.disconnect().await.unwrap();

    fill["cloid"] = Value::Null;
    *state.user_fills_response.lock().await = Some(json!([fill]));
    if orders_unavailable {
        state
            .fail_historical_orders_count
            .store(1, Ordering::Release);
    }
    client.connect().await.unwrap();
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    let [
        OrderEventAny::Filled(filled),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("expected the recovered fill before the cancel: {events:?}");
    };
    let [OrderEventAny::Accepted(accepted)] = before_disconnect.as_slice() else {
        panic!("expected acceptance before disconnect: {before_disconnect:?}");
    };
    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(accepted.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.last_qty, Quantity::from("0.00004"));
    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(
        state.fail_historical_orders_count.load(Ordering::Acquire),
        0
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_explicit_reconnect_closes_parked_cancel_after_failed_fill_history() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-NO-FILLS").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let (canceled, fill) = partial_cancel_and_fill(order.client_order_id(), ts_ms);
    state
        .stream_frames
        .send(order_updates_frame(&[
            canceled.clone(),
            external_canceled_order(998, ts_ms),
        ]))
        .unwrap();
    recv_order_report(&mut rx, "998").await;
    client.disconnect().await.unwrap();

    state.fail_user_fills_count.store(1, Ordering::Release);
    client.connect().await.unwrap();
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [fill]}}))
        .unwrap();
    let late_fill = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await.unwrap() {
                ExecutionEvent::Report(ExecutionReport::Fill(fill)) => break fill,
                ExecutionEvent::Order(event) => panic!("unexpected lifecycle event: {event:?}"),
                _ => {}
            }
        }
    })
    .await
    .expect("expected the late fill to reach reconciliation");

    state
        .stream_frames
        .send(order_updates_frame(&[
            canceled,
            external_canceled_order(999, ts_ms),
        ]))
        .unwrap();
    let replay = recv_order_report(&mut rx, "999").await;

    let [OrderEventAny::Canceled(canceled)] = events.as_slice() else {
        panic!("expected one cancellation after history failed: {events:?}");
    };
    let venue_order_id = VenueOrderId::from("12345");
    assert_eq!(state.fail_user_fills_count.load(Ordering::Acquire), 0);
    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(canceled.venue_order_id, Some(venue_order_id));
    assert_eq!(late_fill.venue_order_id, venue_order_id);
    assert_eq!(late_fill.last_qty, Quantity::from("0.00004"));
    assert!(replay.is_empty());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_older_follow_up_preserves_newer_failed_window() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-OVERLAP").await;
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    state.fail_user_fills_count.store(1, Ordering::Relaxed);
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || async { state.fail_user_fills_count.load(Ordering::Relaxed) == 0 },
        Duration::from_secs(10),
    )
    .await;

    // Hold the older follow-up after its order snapshot, then fail both newer reads
    *state.historical_orders_response.lock().await =
        Some(json!([external_canceled_order(998, ts_ms + 60_000),]));
    state.pause_next_user_fills.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(10), state.info_started.notified())
        .await
        .unwrap();
    state
        .stream_frames
        .send(order_updates_frame(&[external_canceled_order(
            997,
            ts_ms + 60_001,
        )]))
        .unwrap();
    recv_order_report(&mut rx, "997").await;
    state.fail_user_fills_count.store(2, Ordering::Relaxed);
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || async { state.fail_user_fills_count.load(Ordering::Relaxed) == 0 },
        Duration::from_secs(10),
    )
    .await;
    state.info_release.notify_one();
    recv_order_report(&mut rx, "998").await;

    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.0001");
    fill["time"] = json!(ts_ms);
    fill["cloid"] = json!(Cloid::from_client_order_id(order.client_order_id()).to_hex());
    *state.user_fills_response.lock().await = Some(json!([fill]));
    *state.historical_orders_response.lock().await = Some(json!([]));
    request_user_streams_reconnect(&registry).await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Filled(_))).await;

    // A report unique to this follow-up proves it applies before the next reconnect
    *state.historical_orders_response.lock().await =
        Some(json!([external_canceled_order(999, ts_ms + 60_002),]));
    recv_order_report(&mut rx, "999").await;
    *state.historical_orders_response.lock().await = Some(json!([
        external_canceled_order(1000, ts_ms + 1),
        external_canceled_order(1001, ts_ms + 60_003),
    ]));
    request_user_streams_reconnect(&registry).await;
    let mut replayed = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = rx.recv().await {
            if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event {
                replayed.push(report.venue_order_id);
                if report.venue_order_id == VenueOrderId::from("1001") {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(filled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.0001)
    );
    assert_eq!(
        filled.last_px.as_decimal(),
        rust_decimal_macros::dec!(56730)
    );
    assert_eq!(replayed, vec![VenueOrderId::from("1001")]);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_follow_up_read_recovers_fill_missing_from_lagging_history() {
    // The venue history lags its live state, so the first read after the reconnect shows the
    // order still open and no fill; the follow-up read must recover the fill it missed.
    let state = TestServerState::default();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let info_requests = state.info_requests.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-LAG").await;

    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut open_order = historical_order("BTC", 12345);
    open_order["order"]["sz"] = json!("0.0001");
    open_order["order"]["origSz"] = json!("0.0001");
    open_order["order"]["cloid"] = json!(cloid);
    open_order["status"] = json!("open");
    open_order["statusTimestamp"] = json!(ts_ms);
    *historical_orders.lock().await = Some(json!([open_order]));
    let reads_before = history_reads(&info_requests).await.len();

    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;
    wait_until_async(
        || {
            let info_requests = info_requests.clone();
            async move { history_reads(&info_requests).await.len() == reads_before + 2 }
        },
        Duration::from_secs(10),
    )
    .await;

    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.0001");
    fill["time"] = json!(ts_ms + 1);
    fill["cloid"] = json!(cloid);
    let mut filled_order = open_order.clone();
    filled_order["order"]["sz"] = json!("0");
    filled_order["status"] = json!("filled");
    filled_order["statusTimestamp"] = json!(ts_ms + 1);
    *user_fills.lock().await = Some(json!([fill]));
    *historical_orders.lock().await = Some(json!([filled_order]));
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Filled(_))).await;

    let [OrderEventAny::Filled(filled)] = events.as_slice() else {
        panic!("unexpected events from the follow-up read: {events:?}");
    };

    assert_eq!(filled.client_order_id, order.client_order_id());
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(
        filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.0001)
    );
    assert_eq!(
        history_reads(&info_requests).await[reads_before..],
        [
            "historicalOrders",
            "userFills",
            "historicalOrders",
            "userFills"
        ]
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_ignores_stream_copy_of_recovered_bracket_child_fill() {
    // A child fill both recovered and delivered by the resumed stream counts once, otherwise
    // the copy completes the child and cancels the stop-loss while half the position is open.
    let state = TestServerState::default();
    let exchange_request_count = state.exchange_request_count.clone();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let frame_after_user_events_ack = state.frame_after_user_events_ack.clone();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, cid_p, cid_tp, cid_sl) = add_normal_tpsl_bracket(&cache);
    client.submit_order_list(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut parent_fill = user_fill("ETH", 12345);
    parent_fill["px"] = json!("3000.0");
    parent_fill["sz"] = json!("1.0");
    parent_fill["time"] = json!(ts_ms);
    parent_fill["cloid"] = json!(Cloid::from_client_order_id(cid_p).to_hex());
    *user_fills.lock().await = Some(json!([parent_fill]));
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|action| action["orders"].as_array().map(Vec::len))
                    == Some(2)
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let mut child_fill = user_fill("ETH", 777);
    child_fill["side"] = json!("A");
    child_fill["px"] = json!("3200.0");
    child_fill["sz"] = json!("0.5");
    child_fill["time"] = json!(ts_ms + 1);
    child_fill["cloid"] = json!(Cloid::from_client_order_id(cid_tp).to_hex());
    let mut marker_fill = user_fill("ETH", 888);
    marker_fill["time"] = json!(ts_ms + 2);
    *user_fills.lock().await = Some(json!([parent_fill, child_fill]));
    *frame_after_user_events_ack.lock().await = Some(json!({
        "channel": "user",
        "data": {"fills": [child_fill]},
    }));
    let requests_before = *exchange_request_count.lock().await;

    request_user_streams_reconnect(&registry).await;
    // The stream copy waits for the initial read, so the marker follows the recovered fill
    wait_until_async(
        || async {
            client
                .ws_dispatch_state()
                .previous_filled_qty(&cid_tp)
                .is_some()
        },
        Duration::from_secs(15),
    )
    .await;
    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [marker_fill]}}))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = rx.recv().await {
            if let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event
                && fill.venue_order_id == VenueOrderId::from("888")
            {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for the external marker fill");

    assert_eq!(
        client.ws_dispatch_state().previous_filled_qty(&cid_tp),
        Some(Quantity::from("0.5"))
    );
    assert_eq!(*exchange_request_count.lock().await, requests_before);

    // A later partial fill must still be able to resize the active stop-loss.
    let mut next_fill = child_fill;
    next_fill["tid"] = json!(778);
    next_fill["sz"] = json!("0.25");
    next_fill["time"] = json!(ts_ms + 4);
    assert_stop_loss_resized_after_take_profit(&state, &mut rx, cid_sl, next_fill, "0.25").await;
    assert_eq!(*exchange_request_count.lock().await, requests_before + 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_stream_old_leg_cancels_leave_bracket_intact() {
    // Once a modify's replacement is bound, the old leg's cancel streams in; it must neither
    // drop the staged children nor cancel the stop-loss sibling.
    let state = TestServerState::default();
    let exchange_request_count = state.exchange_request_count.clone();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let frame_after_user_events_ack = state.frame_after_user_events_ack.clone();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, cid_p, cid_tp, cid_sl) = add_normal_tpsl_bracket(&cache);
    client.submit_order_list(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let [parent_replacement, parent_old_leg] =
        replaced_order_legs(cid_p, "B", "3000.0", 555, 556, ts_ms);
    *historical_orders.lock().await = Some(json!([
        parent_replacement,
        external_canceled_order(998, ts_ms + 1),
    ]));
    *frame_after_user_events_ack.lock().await = Some(order_updates_frame(&[parent_old_leg]));
    request_user_streams_reconnect(&registry).await;
    recv_order_report(&mut rx, "998").await;
    // Each held old-leg cancel is released right after history, ahead of the marker sent next
    let marker = order_updates_frame(&[external_canceled_order(997, ts_ms + 1)]);
    state.stream_frames.send(marker).unwrap();
    recv_order_report(&mut rx, "997").await;

    let mut parent_fill = user_fill("ETH", 556);
    parent_fill["px"] = json!("3000.0");
    parent_fill["sz"] = json!("1.0");
    parent_fill["time"] = json!(ts_ms + 1);
    parent_fill["cloid"] = json!(Cloid::from_client_order_id(cid_p).to_hex());
    *user_fills.lock().await = Some(json!([parent_fill]));
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|action| action["orders"].as_array().map(Vec::len))
                    == Some(2)
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let [tp_replacement, tp_old_leg] =
        replaced_order_legs(cid_tp, "A", "3200.0", 557, 558, ts_ms + 2);
    *historical_orders.lock().await = Some(json!([
        tp_replacement,
        external_canceled_order(999, ts_ms + 3),
    ]));
    *frame_after_user_events_ack.lock().await = Some(order_updates_frame(&[tp_old_leg]));
    let requests_before = *exchange_request_count.lock().await;

    request_user_streams_reconnect(&registry).await;
    recv_order_report(&mut rx, "999").await;
    let marker = order_updates_frame(&[external_canceled_order(1000, ts_ms + 4)]);
    state.stream_frames.send(marker).unwrap();
    recv_order_report(&mut rx, "1000").await;
    assert_eq!(*exchange_request_count.lock().await, requests_before);

    let mut replacement_fill = user_fill("ETH", 558);
    replacement_fill["side"] = json!("A");
    replacement_fill["px"] = json!("3200.0");
    replacement_fill["sz"] = json!("0.5");
    replacement_fill["time"] = json!(ts_ms + 5);
    replacement_fill["cloid"] = json!(Cloid::from_client_order_id(cid_tp).to_hex());
    assert_stop_loss_resized_after_take_profit(&state, &mut rx, cid_sl, replacement_fill, "0.5")
        .await;
    assert_eq!(*exchange_request_count.lock().await, requests_before + 1);

    client.disconnect().await.unwrap();
}

async fn assert_stop_loss_resized_after_take_profit(
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    stop_loss_id: ClientOrderId,
    fill: Value,
    remaining_qty: &str,
) {
    let timestamp = fill["time"].as_u64().unwrap() - 1;
    let stop_loss_cloid = Cloid::from_client_order_id(stop_loss_id).to_hex();
    let mut stop_loss = historical_order("ETH", 800);
    stop_loss["order"]["side"] = json!("A");
    stop_loss["order"]["sz"] = json!("1.0");
    stop_loss["order"]["origSz"] = json!("1.0");
    stop_loss["order"]["limitPx"] = json!("2800.0");
    stop_loss["order"]["reduceOnly"] = json!(true);
    stop_loss["order"]["cloid"] = json!(stop_loss_cloid);
    stop_loss["status"] = json!("open");
    stop_loss["statusTimestamp"] = json!(timestamp);
    state
        .stream_frames
        .send(order_updates_frame(&[stop_loss]))
        .unwrap();
    recv_order_events_until(rx, |event| {
        matches!(event, OrderEventAny::Accepted(accepted) if accepted.client_order_id == stop_loss_id)
    })
    .await;

    let frame = json!({"channel": "user", "data": {"fills": [fill]}});
    state.stream_frames.send(frame).unwrap();
    wait_until_async(
        || async {
            state
                .last_exchange_action
                .lock()
                .await
                .as_ref()
                .is_some_and(|action| action["type"] == "modify")
        },
        Duration::from_secs(5),
    )
    .await;

    let action = state.last_exchange_action.lock().await.clone().unwrap();
    assert_eq!(action["oid"], json!(stop_loss_cloid));
    assert_eq!(action["order"]["s"], json!(remaining_qty));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_rebinds_modified_bracket_child_before_its_fill() {
    // The take-profit is modified twice and then fills while disconnected. History keeps each
    // leg's latest status only, so the first leg reads as canceled; recovery must rebind the
    // take-profit to its newest leg, apply the fill, and cancel the stop-loss sibling.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, cid_p, cid_tp, cid_sl) = add_normal_tpsl_bracket(&cache);
    client.submit_order_list(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut parent_fill = user_fill("ETH", 12345);
    parent_fill["px"] = json!("3000.0");
    parent_fill["sz"] = json!("1.0");
    parent_fill["time"] = json!(ts_ms);
    parent_fill["cloid"] = json!(Cloid::from_client_order_id(cid_p).to_hex());
    *user_fills.lock().await = Some(json!([parent_fill]));
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|action| action["orders"].as_array().map(Vec::len))
                    == Some(2)
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let tp_cloid = Cloid::from_client_order_id(cid_tp).to_hex();

    let tp_leg = |oid: u64, limit_px: &str, status: &str, created_ms: u64, status_ts_ms: u64| {
        let mut leg = historical_order("ETH", oid);
        leg["order"]["timestamp"] = json!(created_ms);
        leg["order"]["side"] = json!("A");
        leg["order"]["limitPx"] = json!(limit_px);
        leg["order"]["sz"] = json!("1.0");
        leg["order"]["origSz"] = json!("1.0");
        leg["order"]["cloid"] = json!(tp_cloid);
        leg["status"] = json!(status);
        leg["statusTimestamp"] = json!(status_ts_ms);
        leg
    };

    while rx.try_recv().is_ok() {}
    *historical_orders.lock().await =
        Some(json!([tp_leg(700, "3200.0", "open", ts_ms + 1, ts_ms + 1)]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| {
        matches!(event, OrderEventAny::Accepted(accepted) if accepted.client_order_id == cid_tp)
    })
    .await;

    while rx.try_recv().is_ok() {}

    let mut tp_fill = user_fill("ETH", 702);
    tp_fill["side"] = json!("A");
    tp_fill["px"] = json!("3150.0");
    tp_fill["sz"] = json!("1.0");
    tp_fill["time"] = json!(ts_ms + 4);
    tp_fill["cloid"] = json!(tp_cloid);
    *historical_orders.lock().await = Some(json!([
        tp_leg(700, "3200.0", "canceled", ts_ms + 1, ts_ms + 2),
        tp_leg(701, "3175.0", "canceled", ts_ms + 2, ts_ms + 3),
        tp_leg(702, "3150.0", "filled", ts_ms + 3, ts_ms + 4),
    ]));
    *user_fills.lock().await = Some(json!([parent_fill, tp_fill]));

    request_user_streams_reconnect(&registry).await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Filled(_))).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .map(|action| action["type"].clone())
                    == Some(json!("cancelByCloid"))
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let [
        OrderEventAny::Updated(updated_middle),
        OrderEventAny::Updated(updated_newest),
        OrderEventAny::Filled(filled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    let action = last_action.lock().await.clone().unwrap();
    assert_eq!(updated_middle.client_order_id, cid_tp);
    assert_eq!(
        updated_middle.venue_order_id,
        Some(VenueOrderId::from("701"))
    );
    assert_eq!(updated_middle.price, Some(Price::from("3175.00")));
    assert_eq!(updated_newest.client_order_id, cid_tp);
    assert_eq!(
        updated_newest.venue_order_id,
        Some(VenueOrderId::from("702"))
    );
    // History omits a filled leg's limit price, so its rebind keeps the previous leg's
    assert_eq!(updated_newest.price, Some(Price::from("3175.00")));
    assert_eq!(filled.client_order_id, cid_tp);
    assert_eq!(filled.venue_order_id, VenueOrderId::from("702"));
    assert_eq!(filled.last_qty.as_decimal(), rust_decimal_macros::dec!(1));
    assert_eq!(filled.last_px.as_decimal(), rust_decimal_macros::dec!(3150));
    assert_eq!(
        action["cancels"][0]["cloid"],
        json!(Cloid::from_client_order_id(cid_sl).to_hex())
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_holds_recovered_cancel_until_its_modify_resolves() {
    // A modify replaces the order while disconnected, and the first history read shows the old
    // venue order canceled before its replacement appears. The cancel must wait for the modify,
    // so the read that shows the replacement rebinds the order instead of it being closed.
    let state = TestServerState::default();
    let historical_orders = state.historical_orders_response.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-MOD").await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut open_order = historical_order("BTC", 12345);
    open_order["order"]["sz"] = json!("0.0001");
    open_order["order"]["origSz"] = json!("0.0001");
    open_order["order"]["cloid"] =
        json!(Cloid::from_client_order_id(order.client_order_id()).to_hex());
    open_order["status"] = json!("open");
    open_order["statusTimestamp"] = json!(ts_ms);
    *historical_orders.lock().await = Some(json!([open_order]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;

    let order = accept_order_in_cache(&cache, order, VenueOrderId::from("12345"));
    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("12345"))))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let mut canceled_order = open_order.clone();
    canceled_order["status"] = json!("canceled");
    canceled_order["statusTimestamp"] = json!(ts_ms + 1);
    *historical_orders.lock().await = Some(json!([
        canceled_order,
        external_canceled_order(999, ts_ms + 2)
    ]));
    request_user_streams_reconnect(&registry).await;
    let events_while_held = recv_order_report(&mut rx, "999").await;

    let mut replacement = open_order.clone();
    replacement["order"]["oid"] = json!(12346);
    replacement["statusTimestamp"] = json!(ts_ms + 1);
    *historical_orders.lock().await = Some(json!([canceled_order, replacement]));
    request_user_streams_reconnect(&registry).await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Updated(_))).await;

    let [OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("unexpected recovered events: {events:?}");
    };

    assert_eq!(events_while_held, vec![]);
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(updated.venue_order_id, Some(VenueOrderId::from("12346")));
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        None
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_ignores_stream_accepts_of_superseded_legs() {
    // Two modifies land between the resubscription and the history read, so the history and the
    // resumed stream both hold them. Once recovery binds the newest leg, the stream's accept and
    // cancel of the middle leg must neither move the binding back nor close the order.
    let state = TestServerState::default();
    let historical_orders = state.historical_orders_response.clone();
    let frame_after_user_events_ack = state.frame_after_user_events_ack.clone();
    let stream_frames = state.stream_frames.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-OVERLAP").await;

    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();

    let leg = |oid: u64, status: &str, created_ms: u64, status_ts_ms: u64| {
        let mut leg = historical_order("BTC", oid);
        leg["order"]["timestamp"] = json!(created_ms);
        leg["order"]["sz"] = json!("0.0001");
        leg["order"]["origSz"] = json!("0.0001");
        leg["order"]["cloid"] = json!(cloid);
        leg["status"] = json!(status);
        leg["statusTimestamp"] = json!(status_ts_ms);
        leg
    };

    *historical_orders.lock().await = Some(json!([leg(12345, "open", ts_ms, ts_ms)]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;

    while rx.try_recv().is_ok() {}
    *historical_orders.lock().await = Some(json!([
        leg(12345, "canceled", ts_ms, ts_ms + 1),
        leg(12346, "canceled", ts_ms + 1, ts_ms + 2),
        leg(12347, "open", ts_ms + 2, ts_ms + 2),
    ]));
    *frame_after_user_events_ack.lock().await = Some(order_updates_frame(&[
        leg(12346, "open", ts_ms + 1, ts_ms + 1),
        leg(12345, "canceled", ts_ms, ts_ms + 1),
        leg(12346, "canceled", ts_ms + 1, ts_ms + 2),
        leg(12347, "open", ts_ms + 2, ts_ms + 2),
        external_canceled_order(999, ts_ms + 3),
    ]));
    request_user_streams_reconnect(&registry).await;
    let mut events = Vec::new();
    // The untracked marker in the frame does not wait for history, so a second marker sent after
    // the newest leg binds follows every held stream report of the order.
    let mut marker = "999";
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = rx.recv().await {
            match event {
                ExecutionEvent::Order(event) => {
                    let bound_newest = matches!(&event, OrderEventAny::Updated(updated)
                        if updated.venue_order_id == Some(VenueOrderId::from("12347")));
                    events.push(event);

                    if bound_newest {
                        stream_frames
                            .send(order_updates_frame(&[external_canceled_order(
                                1000,
                                ts_ms + 4,
                            )]))
                            .unwrap();
                    }
                }
                ExecutionEvent::Report(ExecutionReport::Order(report))
                    if report.venue_order_id == VenueOrderId::from(marker) =>
                {
                    if marker == "1000" {
                        break;
                    }
                    marker = "1000";
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for the external marker orders");

    let [
        OrderEventAny::Updated(updated_middle),
        OrderEventAny::Updated(updated_newest),
    ] = events.as_slice()
    else {
        panic!("unexpected events after recovery: {events:?}");
    };

    assert_eq!(updated_middle.client_order_id, order.client_order_id());
    assert_eq!(
        updated_middle.venue_order_id,
        Some(VenueOrderId::from("12346"))
    );
    assert_eq!(updated_newest.client_order_id, order.client_order_id());
    assert_eq!(
        updated_newest.venue_order_id,
        Some(VenueOrderId::from("12347"))
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_rebinds_through_queued_modifies_before_the_close() {
    // Two modifies are queued when the socket drops, both replace the order, and the second
    // replacement is canceled before reconnect. Recovery must rebind through each leg with its
    // own modify's target and then apply the cancel, not leave a modify to hide it.
    let state = TestServerState::default();
    let historical_orders = state.historical_orders_response.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-MODS").await;

    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();

    let leg = |oid: u64, status: &str, created_ms: u64, status_ts_ms: u64| {
        let mut leg = historical_order("BTC", oid);
        leg["order"]["timestamp"] = json!(created_ms);
        leg["order"]["sz"] = json!("0.0001");
        leg["order"]["origSz"] = json!("0.0001");
        leg["order"]["cloid"] = json!(cloid);
        leg["status"] = json!(status);
        leg["statusTimestamp"] = json!(status_ts_ms);
        leg
    };

    *historical_orders.lock().await = Some(json!([leg(12345, "open", ts_ms, ts_ms)]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;

    let order = accept_order_in_cache(&cache, order, VenueOrderId::from("12345"));

    let second_modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.0003")),
        Some(Price::from("56900.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("12345"))))
        .unwrap();
    client.modify_order(second_modify).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}
    *historical_orders.lock().await = Some(json!([
        leg(12345, "canceled", ts_ms, ts_ms + 1),
        leg(12346, "canceled", ts_ms + 1, ts_ms + 2),
        leg(12347, "canceled", ts_ms + 2, ts_ms + 3),
    ]));
    request_user_streams_reconnect(&registry).await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    let [
        OrderEventAny::Updated(updated_middle),
        OrderEventAny::Updated(updated_newest),
        OrderEventAny::Canceled(canceled),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    assert_eq!(updated_middle.client_order_id, order.client_order_id());
    assert_eq!(
        updated_middle.venue_order_id,
        Some(VenueOrderId::from("12346"))
    );
    assert_eq!(updated_middle.quantity, Quantity::from("0.0002"));
    assert_eq!(updated_newest.client_order_id, order.client_order_id());
    assert_eq!(
        updated_newest.venue_order_id,
        Some(VenueOrderId::from("12347"))
    );
    assert_eq!(updated_newest.quantity, Quantity::from("0.0003"));
    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(canceled.venue_order_id, Some(VenueOrderId::from("12347")));
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        None
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::fill_before_the_modify(2)]
#[case::fill_in_the_modify_block(3)]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_reduces_oversized_replacement_after_middle_leg_fill(
    #[case] fill_offset_ms: u64,
) {
    // Two modifies of 0.0002 are queued when the socket drops. The first replacement fills
    // 0.0001 before the second replaces it (in an earlier block, or in the same block, so with
    // the same timestamp), and the venue rests the second at the full 0.0002 it was sent with.
    // Recovery must apply each leg in turn and reduce the resting replacement to the 0.0001
    // still owed, not send that reduction to the replaced leg.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-CORR").await;

    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();

    let leg =
        |oid: u64, limit_px: &str, size: &str, status: &str, created_ms: u64, status_ts_ms: u64| {
            let mut leg = historical_order("BTC", oid);
            leg["order"]["timestamp"] = json!(created_ms);
            leg["order"]["limitPx"] = json!(limit_px);
            leg["order"]["sz"] = json!(size);
            leg["order"]["origSz"] = json!(size);
            leg["order"]["cloid"] = json!(cloid);
            leg["status"] = json!(status);
            leg["statusTimestamp"] = json!(status_ts_ms);
            leg
        };

    *historical_orders.lock().await = Some(json!([leg(
        12345, "56730.0", "0.0001", "open", ts_ms, ts_ms
    )]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;

    let order = accept_order_in_cache(&cache, order, VenueOrderId::from("12345"));

    let second_modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56900.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("12345"))))
        .unwrap();
    client.modify_order(second_modify).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}
    let mut middle_fill = user_fill("BTC", 12346);
    middle_fill["px"] = json!("56800.0");
    middle_fill["sz"] = json!("0.0001");
    middle_fill["time"] = json!(ts_ms + fill_offset_ms);
    middle_fill["cloid"] = json!(cloid);
    *historical_orders.lock().await = Some(json!([
        leg(12345, "56730.0", "0.0001", "canceled", ts_ms, ts_ms + 1),
        leg(12346, "56800.0", "0.0001", "canceled", ts_ms + 1, ts_ms + 3),
        leg(12347, "56900.0", "0.0002", "open", ts_ms + 3, ts_ms + 3),
    ]));
    *user_fills.lock().await = Some(json!([middle_fill]));
    request_user_streams_reconnect(&registry).await;
    let events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Updated(updated) if updated.venue_order_id == Some(VenueOrderId::from("12347")))).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action.lock().await.as_ref().is_some_and(|action| {
                    action["type"] == json!("modify") && action["oid"] == json!(12347)
                })
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let [
        OrderEventAny::Updated(updated_middle),
        OrderEventAny::Filled(filled),
        OrderEventAny::Updated(updated_newest),
    ] = events.as_slice()
    else {
        panic!("unexpected recovered events: {events:?}");
    };

    let action = last_action.lock().await.clone().unwrap();
    assert_eq!(
        updated_middle.venue_order_id,
        Some(VenueOrderId::from("12346"))
    );
    assert_eq!(updated_middle.quantity, Quantity::from("0.0002"));
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12346"));
    assert_eq!(filled.last_qty, Quantity::from("0.0001"));
    assert_eq!(
        updated_newest.venue_order_id,
        Some(VenueOrderId::from("12347"))
    );
    assert_eq!(updated_newest.quantity, Quantity::from("0.0002"));
    assert_eq!(action["order"]["s"], json!("0.0001"));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_applies_replacement_cancel_once_reduce_and_modify_fail() {
    // Recovery finds an open oversized replacement and starts a corrective reduce, then a live
    // cancel arrives while that reduce and a strategy modify are in flight, both fail before
    // the held cancellation closes the order.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let frame_after_user_events_ack = state.frame_after_user_events_ack.clone();
    let pause_next_exchange = state.pause_next_exchange.clone();
    let pause_release = state.pause_release.clone();
    let inner_order_error_next = state.inner_order_error_next.clone();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let mut config = create_test_exec_config(addr);
    config.ws_post_timeout_secs = 15;
    let (mut client, mut rx, cache) =
        registry.scope(|| create_test_execution_client_from_config(config));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = submit_resting_limit_order(&client, &mut rx, &cache, "O-RECONNECT-DEAD").await;

    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();

    let leg =
        |oid: u64, limit_px: &str, size: &str, status: &str, created_ms: u64, status_ts_ms: u64| {
            let mut leg = historical_order("BTC", oid);
            leg["order"]["timestamp"] = json!(created_ms);
            leg["order"]["limitPx"] = json!(limit_px);
            leg["order"]["sz"] = json!(size);
            leg["order"]["origSz"] = json!(size);
            leg["order"]["cloid"] = json!(cloid);
            leg["status"] = json!(status);
            leg["statusTimestamp"] = json!(status_ts_ms);
            leg
        };

    *historical_orders.lock().await = Some(json!([leg(
        12345, "56730.0", "0.0001", "open", ts_ms, ts_ms
    )]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(_))).await;

    let order = accept_order_in_cache(&cache, order, VenueOrderId::from("12345"));

    let second_modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56900.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("12345"))))
        .unwrap();
    client.modify_order(second_modify).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}
    let mut middle_fill = user_fill("BTC", 12346);
    middle_fill["px"] = json!("56800.0");
    middle_fill["sz"] = json!("0.0001");
    middle_fill["time"] = json!(ts_ms + 2);
    middle_fill["cloid"] = json!(cloid);
    *historical_orders.lock().await = Some(json!([
        leg(12345, "56730.0", "0.0001", "canceled", ts_ms, ts_ms + 1),
        leg(12346, "56800.0", "0.0001", "canceled", ts_ms + 1, ts_ms + 3),
        leg(12347, "56900.0", "0.0002", "open", ts_ms + 3, ts_ms + 3),
        external_canceled_order(999, ts_ms + 5),
    ]));
    *user_fills.lock().await = Some(json!([middle_fill]));
    *frame_after_user_events_ack.lock().await = Some(order_updates_frame(&[leg(
        12347,
        "56900.0",
        "0.0002",
        "canceled",
        ts_ms + 3,
        ts_ms + 4,
    )]));
    pause_next_exchange.store(true, Ordering::Relaxed);
    inner_order_error_next.store(true, Ordering::Relaxed);

    request_user_streams_reconnect(&registry).await;
    let recovered_events = recv_order_report(&mut rx, "999").await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action.lock().await.as_ref().is_some_and(|action| {
                    action["type"] == json!("modify") && action["oid"] == json!(12347)
                })
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let corrective = last_action.lock().await.clone().unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.ws_post_paused.notified())
        .await
        .expect("the corrective reduce was not held");
    let (send_marker, marker) = tokio::sync::oneshot::channel();
    *state.frame_during_paused_post.lock().await = Some(marker);
    pause_next_exchange.store(true, Ordering::Relaxed);
    let command = make_modify_cmd(&order, Some(VenueOrderId::from("12347")));
    let modified_size = command.quantity.unwrap().as_decimal();
    client.modify_order(command).unwrap();
    pause_release.notify_one();
    wait_until_async(
        || {
            let last_action = last_action.clone();
            let cloid = cloid.clone();
            async move {
                last_action.lock().await.as_ref().is_some_and(|action| {
                    action["type"] == json!("modify") && action["oid"] == json!(cloid)
                })
            }
        },
        Duration::from_secs(10),
    )
    .await;

    wait_until_async(
        || async {
            client
                .ws_dispatch_state()
                .modify_request(&order.client_order_id())
                .is_some_and(|request| request.size == modified_size)
        },
        Duration::from_secs(5),
    )
    .await;

    let marker = order_updates_frame(&[external_canceled_order(998, ts_ms + 6)]);
    send_marker.send(marker).unwrap();
    let events_after_reduce = recv_order_report(&mut rx, "998").await;

    inner_order_error_next.store(true, Ordering::Relaxed);
    pause_release.notify_one();
    let events_after_modify =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;

    let [
        OrderEventAny::Updated(updated_middle),
        OrderEventAny::Filled(filled),
        OrderEventAny::Updated(updated_newest),
    ] = recovered_events.as_slice()
    else {
        panic!("unexpected recovered events: {recovered_events:?}");
    };

    let Some((OrderEventAny::Canceled(canceled), before_cancel)) = events_after_modify.split_last()
    else {
        panic!("unexpected events after the failed modify: {events_after_modify:?}");
    };

    assert_eq!(
        updated_middle.venue_order_id,
        Some(VenueOrderId::from("12346"))
    );
    assert_eq!(filled.venue_order_id, VenueOrderId::from("12346"));
    assert_eq!(
        updated_newest.venue_order_id,
        Some(VenueOrderId::from("12347"))
    );
    assert_eq!(corrective["order"]["s"], json!("0.0001"));
    assert_eq!(events_after_reduce, vec![]);
    assert!(
        before_cancel
            .iter()
            .all(|event| matches!(event, OrderEventAny::ModifyRejected(_))),
        "unexpected events before the cancel: {before_cancel:?}"
    );
    assert_eq!(canceled.client_order_id, order.client_order_id());
    assert_eq!(canceled.venue_order_id, Some(VenueOrderId::from("12347")));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_applies_stop_loss_cancel_after_failed_resize() {
    // A take-profit partial fill resizes the stop-loss, and the venue had already canceled the
    // stop-loss, so the resize fails. The stop-loss cancel, held while the resize was in flight,
    // must still close the stop-loss and cancel its take-profit sibling.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let user_fills = state.user_fills_response.clone();
    let historical_orders = state.historical_orders_response.clone();
    let pause_next_exchange = state.pause_next_exchange.clone();
    let pause_release = state.pause_release.clone();
    let inner_order_error_next = state.inner_order_error_next.clone();
    let addr = start_mock_server(state).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, cid_p, cid_tp, cid_sl) = add_normal_tpsl_bracket(&cache);
    client.submit_order_list(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let ts_ms = get_atomic_clock_realtime().get_time_ns().as_millis();
    let mut parent_fill = user_fill("ETH", 12345);
    parent_fill["px"] = json!("3000.0");
    parent_fill["sz"] = json!("1.0");
    parent_fill["time"] = json!(ts_ms);
    parent_fill["cloid"] = json!(Cloid::from_client_order_id(cid_p).to_hex());
    *user_fills.lock().await = Some(json!([parent_fill]));
    request_user_streams_reconnect(&registry).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|action| action["orders"].as_array().map(Vec::len))
                    == Some(2)
            }
        },
        Duration::from_secs(10),
    )
    .await;

    while rx.try_recv().is_ok() {}
    let sl_cloid = Cloid::from_client_order_id(cid_sl).to_hex();

    let sl_leg = |status: &str, status_ts_ms: u64| {
        let mut leg = historical_order("ETH", 800);
        leg["order"]["side"] = json!("A");
        leg["order"]["limitPx"] = json!("2800.0");
        leg["order"]["sz"] = json!("1.0");
        leg["order"]["origSz"] = json!("1.0");
        leg["order"]["reduceOnly"] = json!(true);
        leg["order"]["cloid"] = json!(sl_cloid);
        leg["status"] = json!(status);
        leg["statusTimestamp"] = json!(status_ts_ms);
        leg
    };

    *historical_orders.lock().await = Some(json!([sl_leg("open", ts_ms + 1)]));
    request_user_streams_reconnect(&registry).await;
    recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Accepted(accepted) if accepted.client_order_id == cid_sl)).await;

    let tp_cloid = Cloid::from_client_order_id(cid_tp).to_hex();
    let mut tp_fill = user_fill("ETH", 700);
    tp_fill["side"] = json!("A");
    tp_fill["px"] = json!("3200.0");
    tp_fill["sz"] = json!("0.5");
    tp_fill["time"] = json!(ts_ms + 2);
    tp_fill["cloid"] = json!(tp_cloid);
    *user_fills.lock().await = Some(json!([parent_fill, tp_fill]));
    *historical_orders.lock().await = Some(json!([
        sl_leg("reduceOnlyCanceled", ts_ms + 3),
        external_canceled_order(999, ts_ms + 4),
    ]));
    pause_next_exchange.store(true, Ordering::Relaxed);
    inner_order_error_next.store(true, Ordering::Relaxed);

    request_user_streams_reconnect(&registry).await;
    let recovered_events = recv_order_report(&mut rx, "999").await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .is_some_and(|action| action["type"] == json!("modify"))
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let resize = last_action.lock().await.clone().unwrap();
    pause_release.notify_one();
    let released_events =
        recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_))).await;
    wait_until_async(
        || {
            let last_action = last_action.clone();
            async move {
                last_action
                    .lock()
                    .await
                    .as_ref()
                    .is_some_and(|action| action["type"] == json!("cancelByCloid"))
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let [
        OrderEventAny::Accepted(tp_accepted),
        OrderEventAny::Filled(tp_filled),
    ] = recovered_events.as_slice()
    else {
        panic!("unexpected recovered events: {recovered_events:?}");
    };

    let [OrderEventAny::Canceled(sl_canceled)] = released_events.as_slice() else {
        panic!("unexpected events after the failed resize: {released_events:?}");
    };

    let sibling_cancel = last_action.lock().await.clone().unwrap();
    assert_eq!(tp_accepted.client_order_id, cid_tp);
    assert_eq!(tp_filled.client_order_id, cid_tp);
    assert_eq!(
        tp_filled.last_qty.as_decimal(),
        rust_decimal_macros::dec!(0.5)
    );
    assert_eq!(resize["oid"], json!(sl_cloid));
    assert_eq!(resize["order"]["s"], json!("0.5"));
    assert_eq!(sl_canceled.client_order_id, cid_sl);
    assert_eq!(sl_canceled.venue_order_id, Some(VenueOrderId::from("800")));
    assert_eq!(sibling_cancel["cancels"][0]["cloid"], json!(tp_cloid));

    client.disconnect().await.unwrap();
}

// History rows of a cancel-replace modify: the replacement leg open and the old leg canceled
fn replaced_order_legs(
    client_order_id: ClientOrderId,
    side: &str,
    limit_px: &str,
    old_oid: u64,
    new_oid: u64,
    ts_ms: u64,
) -> [Value; 2] {
    let mut replacement = historical_order("ETH", new_oid);
    replacement["order"]["side"] = json!(side);
    replacement["order"]["limitPx"] = json!(limit_px);
    replacement["order"]["sz"] = json!("1.0");
    replacement["order"]["origSz"] = json!("1.0");
    replacement["order"]["cloid"] = json!(Cloid::from_client_order_id(client_order_id).to_hex());
    replacement["status"] = json!("open");
    replacement["statusTimestamp"] = json!(ts_ms);
    let mut old_leg = replacement.clone();
    old_leg["order"]["oid"] = json!(old_oid);
    old_leg["status"] = json!("canceled");
    [replacement, old_leg]
}

fn order_updates_frame(rows: &[Value]) -> Value {
    json!({"channel": "orderUpdates", "data": rows})
}

fn external_canceled_order(oid: u64, ts_ms: u64) -> Value {
    let mut order = historical_order("ETH", oid);
    order["status"] = json!("canceled");
    order["statusTimestamp"] = json!(ts_ms);
    order
}

// The resting test order's cancel after a partial fill, and that fill
fn partial_cancel_and_fill(client_order_id: ClientOrderId, ts_ms: u64) -> (Value, Value) {
    let cloid = Cloid::from_client_order_id(client_order_id).to_hex();
    let mut canceled = historical_order("BTC", 12345);
    canceled["order"]["limitPx"] = json!("56730.0");
    canceled["order"]["origSz"] = json!("0.0001");
    canceled["order"]["sz"] = json!("0.00006");
    canceled["order"]["cloid"] = json!(cloid);
    canceled["status"] = json!("canceled");
    canceled["statusTimestamp"] = json!(ts_ms);
    let mut fill = user_fill("BTC", 12345);
    fill["px"] = json!("56730.0");
    fill["sz"] = json!("0.00004");
    fill["time"] = json!(ts_ms);
    fill["cloid"] = json!(cloid);
    (canceled, fill)
}

// Returns the order events emitted before the report
async fn recv_order_report(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    venue_order_id: &str,
) -> Vec<OrderEventAny> {
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = rx.recv().await {
            match event {
                ExecutionEvent::Order(event) => events.push(event),
                ExecutionEvent::Report(ExecutionReport::Order(report))
                    if report.venue_order_id == VenueOrderId::from(venue_order_id) =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for the external order report");

    events
}

async fn submit_resting_limit_order(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
    client_order_id: &str,
) -> OrderAny {
    let order = make_limit_order(client_order_id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&order)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    order
}

async fn request_user_streams_reconnect(registry: &SocketReconnectRegistry) {
    let handle = registry
        .handle(
            *HYPERLIQUID_CLIENT_ID,
            Ustr::from("hyperliquid-user-streams"),
        )
        .unwrap();
    // A request made while the previous reconnect is finishing does not start a new cycle.
    wait_until_async(
        || async {
            match handle.request_reconnect() {
                SocketReconnectRequestOutcome::Accepted => true,
                SocketReconnectRequestOutcome::AlreadyReconnecting => false,
                outcome => panic!("reconnect request failed: {outcome:?}"),
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn assert_partial_cancel_stays_parked(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) {
    // Pending cancels expire after five seconds on the live runtime.
    let update = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let event = rx.recv().await.expect("execution event sender closed");
            if !matches!(event, ExecutionEvent::Account(_)) {
                break event;
            }
        }
    })
    .await;

    assert!(
        update.is_err(),
        "execution update escaped recovery: {update:?}"
    );
}

async fn recv_order_events_until(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    last: impl Fn(&OrderEventAny) -> bool,
) -> Vec<OrderEventAny> {
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = rx.recv().await {
            if let ExecutionEvent::Order(event) = event {
                let done = last(&event);
                events.push(event);

                if done {
                    break;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for recovered order events");

    events
}

async fn history_reads(info_requests: &tokio::sync::Mutex<Vec<Value>>) -> Vec<String> {
    info_requests
        .lock()
        .await
        .iter()
        .filter_map(|request| request["type"].as_str())
        .filter(|kind| matches!(*kind, "historicalOrders" | "userFills"))
        .map(String::from)
        .collect()
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_account_does_not_block_within_runtime() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    let result = client.query_account(cmd);
    assert!(result.is_ok());

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for account event")
        .expect("channel closed without event");

    assert!(matches!(event, ExecutionEvent::Account(_)));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_account_emits_spot_balances() {
    let state = TestServerState::default();
    // Populate spot response with non-USDC holdings that the execution client
    // must surface on the emitted AccountState.
    *state.spot_clearinghouse_response.lock().await = Some(json!({
        "balances": [
            {"coin": "USDC", "token": 0, "total": "150", "hold": "0", "entryNtl": "0"},
            {"coin": "PURR", "token": 1, "total": "2000", "hold": "100", "entryNtl": "1234.56"},
            {"coin": "HYPE", "token": 150, "total": "5.2", "hold": "0", "entryNtl": "75.4"}
        ]
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.query_account(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for account event")
        .expect("channel closed without event");

    let ExecutionEvent::Account(account_state) = event else {
        panic!("expected ExecutionEvent::Account, was {event:?}");
    };

    let codes: Vec<&str> = account_state
        .balances
        .iter()
        .map(|b| b.currency.code.as_str())
        .collect();

    // Perp summary is present (10000 USDC) so spot USDC must be skipped,
    // but non-USDC spot tokens must appear
    assert!(codes.contains(&"USDC"), "USDC missing, found: {codes:?}");
    assert!(codes.contains(&"PURR"), "PURR missing, found: {codes:?}");
    assert!(codes.contains(&"HYPE"), "HYPE missing, found: {codes:?}");

    let purr = account_state
        .balances
        .iter()
        .find(|b| b.currency.code == "PURR")
        .unwrap();
    assert_eq!(purr.total.as_f64(), 2000.0);
    assert_eq!(purr.locked.as_f64(), 100.0);
    assert_eq!(purr.free.as_f64(), 1900.0);

    let usdc_count = codes.iter().filter(|c| **c == "USDC").count();
    assert_eq!(usdc_count, 1, "USDC must not be duplicated");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_account_propagates_spot_endpoint_failure() {
    // Force spotClearinghouseState to return a shape-mismatched payload.
    // serde_json::from_value fails in the execution client's task, and
    // the spawned future should bail out before emitting an AccountState.
    let state = TestServerState::default();
    *state.spot_clearinghouse_response.lock().await = Some(json!({
        "balances": "this-should-be-an-array"
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.query_account(cmd).unwrap();

    // With the spot payload malformed, the spawned task should log and
    // bail out before emitting an AccountState.
    let events = drain_settled_events(&client, &mut rx).await;

    assert!(
        events.is_empty(),
        "no AccountState must be emitted when spot state fails to parse, was {events:?}"
    );
}

async fn set_unified_account_state(state: &TestServerState) {
    // Unified account: negative default-dex `totalRawUsd`, collateral in spot USDC
    *state.user_abstraction_response.lock().await = Some(json!("unifiedAccount"));
    *state.perp_clearinghouse_response.lock().await = Some(load_json(
        "http_clearinghouse_state_unified_open_positions.json",
    ));
    *state.spot_clearinghouse_response.lock().await = Some(json!({
        "balances": [
            {"coin": "USDC", "token": 0, "total": "512.25", "hold": "420.0", "entryNtl": "0.0"}
        ]
    }));
}

fn assert_unified_usdc(account_state: &AccountState) {
    assert_eq!(
        account_state
            .info
            .as_ref()
            .and_then(|info| info.get_bool(BALANCES_ARE_EQUITY_INFO_KEY)),
        Some(true),
    );
    let usdc = account_state
        .balances
        .iter()
        .find(|b| b.currency.code == "USDC")
        .expect("USDC balance missing");
    assert_eq!(usdc.total.as_decimal(), rust_decimal_macros::dec!(512.25));
    assert_eq!(usdc.free.as_decimal(), rust_decimal_macros::dec!(92.25));
    assert_eq!(account_state.margins.len(), 1);
    assert_eq!(
        account_state.margins[0].initial.as_decimal(),
        rust_decimal_macros::dec!(420.0)
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_account_unified_account_uses_spot_usdc() {
    let state = TestServerState::default();
    set_unified_account_state(&state).await;
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.query_account(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for account event")
        .expect("channel closed without event");

    let ExecutionEvent::Account(account_state) = event else {
        panic!("expected ExecutionEvent::Account, was {event:?}");
    };
    assert_unified_usdc(&account_state);
}

#[rstest]
#[case::object(json!({"unexpected": "shape"}))]
#[case::null_valued_object(json!({"unexpected": null}))]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_account_propagates_user_abstraction_failure(#[case] response: Value) {
    let state = TestServerState::default();
    *state.user_abstraction_response.lock().await = Some(response);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.query_account(cmd).unwrap();

    let events = drain_settled_events(&client, &mut rx).await;

    assert!(
        events.is_empty(),
        "no AccountState must be emitted when the account mode cannot be read, was {events:?}"
    );
    // The silence must come from the unreadable mode, not from the task never reaching it
    let requested_abstraction = state
        .info_requests
        .lock()
        .await
        .iter()
        .any(|request| request.get("type").and_then(Value::as_str) == Some("userAbstraction"));
    assert!(
        requested_abstraction,
        "query_account must have requested userAbstraction"
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_fails_when_user_abstraction_unreadable() {
    let state = TestServerState::default();
    set_unified_account_state(&state).await;
    *state.user_abstraction_response.lock().await = Some(json!({"unexpected": null}));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();
    let err = client
        .connect()
        .await
        .expect_err("connect must fail when the account mode cannot be read");

    assert!(
        format!("{err:#}").contains("user abstraction"),
        "error must reference the failing abstraction fetch; got: {err:#}",
    );
    assert!(!client.is_connected());

    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, ExecutionEvent::Account(_)),
            "no AccountState must be emitted when connect fails; got {event:?}",
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_state_stream_updates_without_query(
    #[values("disabled", "unifiedAccount", "portfolioMargin")] abstraction: &str,
    #[values(false, true)] reconnect: bool,
) {
    let state = TestServerState::default();
    *state.user_abstraction_response.lock().await = Some(json!(abstraction));
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let ExecutionEvent::Account(initial) = rx.recv().await.unwrap() else {
        panic!("expected initial account state");
    };
    let expected = (abstraction == "unifiedAccount").then_some(true);
    assert_eq!(
        initial
            .info
            .as_ref()
            .and_then(|info| info.get_bool(BALANCES_ARE_EQUITY_INFO_KEY)),
        expected,
    );

    wait_until_async(
        || async { state.ws_subscriptions.lock().await.len() == 4 },
        Duration::from_secs(5),
    )
    .await;

    if reconnect {
        request_user_streams_reconnect(&registry).await;
        wait_until_async(
            || async { state.ws_subscriptions.lock().await.len() == 8 },
            Duration::from_secs(5),
        )
        .await;
    }

    let subscriptions = state.ws_subscriptions.lock().await.clone();
    let spot_subscriptions: Vec<_> = subscriptions
        .iter()
        .filter(|subscription| subscription["type"] == "spotState")
        .collect();
    assert_eq!(spot_subscriptions.len(), if reconnect { 2 } else { 1 });
    assert_eq!(
        spot_subscriptions
            .iter()
            .map(|subscription| subscription["isPortfolioMargin"].clone())
            .collect::<Vec<_>>(),
        vec![json!(abstraction == "portfolioMargin"); spot_subscriptions.len()],
    );

    let account_requests = |requests: &[Value]| {
        requests
            .iter()
            .filter(|request| {
                matches!(
                    request["type"].as_str(),
                    Some("clearinghouseState" | "spotClearinghouseState" | "userAbstraction")
                )
            })
            .cloned()
            .collect::<Vec<_>>()
    };

    let requests_before = account_requests(&state.info_requests.lock().await);
    let frames = load_json("ws_account_states.json");
    for (channel, has_spot) in [("perp", false), ("spot", true), ("perp", true)] {
        state.stream_frames.send(frames[channel].clone()).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("account stream must emit without QueryAccount")
            .unwrap();

        let ExecutionEvent::Account(account) = event else {
            panic!("expected account state, was {event:?}");
        };

        let usdc = account
            .balances
            .iter()
            .find(|b| b.currency == Currency::USDC())
            .unwrap();
        let spot_collateral = abstraction != "disabled";

        let (total, locked, free, margin) = match (has_spot, spot_collateral) {
            (false, true) => (dec!(0), dec!(0), dec!(0), None),
            (true, true) => (dec!(456.78), dec!(23.45), dec!(433.33), Some(dec!(23.45))),
            (_, false) => (dec!(1229.34), dec!(73.68), dec!(1155.66), Some(dec!(78.9))),
        };

        assert_eq!(account.account_id, AccountId::from("HYPERLIQUID-001"));
        assert_eq!(account.account_type, AccountType::Margin);
        assert_eq!(account.base_currency, None);
        assert_eq!(account.info, initial.info);
        assert!(account.is_reported);
        assert_eq!(usdc.total.as_decimal(), total);
        assert_eq!(usdc.locked.as_decimal(), locked);
        assert_eq!(usdc.free.as_decimal(), free);
        assert_eq!(account.margins.len(), usize::from(margin.is_some()));

        if let Some(margin) = margin {
            assert_eq!(account.margins[0].initial.as_decimal(), margin);
            assert_eq!(account.margins[0].maintenance.as_decimal(), margin);
            assert_eq!(account.margins[0].currency, Currency::USDC());
            assert_eq!(account.margins[0].instrument_id, None);
        }

        assert_eq!(account.balances.len(), if has_spot { 2 } else { 1 });

        if has_spot {
            let hype = account
                .balances
                .iter()
                .find(|b| b.currency.code == "HYPE")
                .unwrap();
            assert_eq!(hype.total.as_decimal(), dec!(6.54));
            assert_eq!(hype.locked.as_decimal(), dec!(1.23));
            assert_eq!(hype.free.as_decimal(), dec!(5.31));
        }

        cache.borrow_mut().update_account_state(&account).unwrap();
        let cache = cache.borrow();
        let cached = cache.account(&account.account_id).unwrap();
        assert_eq!(cached.balances()[&Currency::USDC()], *usdc);
    }

    assert_eq!(
        account_requests(&state.info_requests.lock().await),
        requests_before
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_state_stream_clears_zero_spot_balances(
    #[values("disabled", "unifiedAccount", "portfolioMargin")] abstraction: &str,
) {
    let frames = load_json("ws_account_states.json");
    let state = TestServerState::default();
    *state.user_abstraction_response.lock().await = Some(json!(abstraction));
    *state.perp_clearinghouse_response.lock().await =
        Some(frames["perp"]["data"]["clearinghouseState"].clone());
    *state.spot_clearinghouse_response.lock().await =
        Some(frames["spot"]["data"]["spotState"].clone());
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let ExecutionEvent::Account(initial) = rx.recv().await.unwrap() else {
        panic!("expected initial account state");
    };

    cache.borrow_mut().update_account_state(&initial).unwrap();

    state
        .stream_frames
        .send(frames["spot_zero"].clone())
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("zero spot balances must emit an account update")
        .unwrap();

    let ExecutionEvent::Account(account) = event else {
        panic!("expected account state, was {event:?}");
    };

    let usdc = if abstraction == "disabled" {
        AccountBalance::new(
            Money::from("1229.34 USDC"),
            Money::from("73.68 USDC"),
            Money::from("1155.66 USDC"),
        )
    } else {
        let zero = Money::zero(Currency::USDC());
        AccountBalance::new(zero, zero, zero)
    };

    let hype_zero = Money::from("0 HYPE");
    let hype = AccountBalance::new(hype_zero, hype_zero, hype_zero);

    let margins = if abstraction == "disabled" {
        let margin = Money::from("78.9 USDC");
        vec![MarginBalance::new(margin, margin, None)]
    } else {
        vec![]
    };

    assert_eq!(account.balances, vec![usdc, hype]);
    assert_eq!(account.margins, margins);
    cache.borrow_mut().update_account_state(&account).unwrap();
    let balances = cache
        .borrow()
        .account(&account.account_id)
        .unwrap()
        .balances();
    assert_eq!(balances[&Currency::USDC()], usdc);
    assert_eq!(balances[&hype.currency], hype);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_account_state_stream_accepts_empty_spot_balances() {
    let state = TestServerState::default();
    *state.user_abstraction_response.lock().await = Some(json!("unifiedAccount"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    assert!(matches!(
        rx.recv().await.unwrap(),
        ExecutionEvent::Account(_)
    ));

    let mut frame = load_json("ws_account_states.json")["spot"].clone();
    frame["data"]["spotState"]["balances"]
        .as_array_mut()
        .unwrap()
        .clear();
    state.stream_frames.send(frame).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("an explicitly empty balance list must emit an account update")
        .unwrap();

    let ExecutionEvent::Account(account) = event else {
        panic!("expected account state, was {event:?}");
    };

    let zero = Money::zero(Currency::USDC());
    let balance = AccountBalance::new(zero, zero, zero);

    assert_eq!(account.balances, vec![balance]);
    assert_eq!(account.margins, vec![]);
    cache.borrow_mut().update_account_state(&account).unwrap();
    assert_eq!(
        cache
            .borrow()
            .account(&account.account_id)
            .unwrap()
            .balances()[&Currency::USDC()],
        balance
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::invalid_spot_decimal("spot", "unifiedAccount", "/data/spotState/balances/0/total", Some(json!("not-a-decimal")))]
#[case::missing_spot_balances("spot", "unifiedAccount", "/data/spotState/balances", None)]
#[case::spot_conversion_failure("spot", "unifiedAccount", "/data/spotState/balances/0/total", Some(json!("99999999999999999999.99")))]
#[case::perp_conversion_failure("perp", "disabled", "/data/clearinghouseState/crossMarginSummary/totalRawUsd", Some(json!("99999999999999999999.99")))]
#[case::empty_perp_state("perp", "disabled", "/data/clearinghouseState", Some(json!({})))]
#[case::missing_cross_summary(
    "perp",
    "disabled",
    "/data/clearinghouseState/crossMarginSummary",
    None
)]
#[case::null_cross_summary(
    "perp",
    "disabled",
    "/data/clearinghouseState/crossMarginSummary",
    Some(Value::Null)
)]
#[case::missing_withdrawable("perp", "disabled", "/data/clearinghouseState/withdrawable", None)]
#[case::null_withdrawable(
    "perp",
    "disabled",
    "/data/clearinghouseState/withdrawable",
    Some(Value::Null)
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_state_stream_retains_valid_snapshots(
    #[case] channel: &str,
    #[case] abstraction: &str,
    #[case] pointer: &str,
    #[case] invalid_value: Option<Value>,
) {
    let frames = load_json("ws_account_states.json");
    let state = TestServerState::default();
    *state.user_abstraction_response.lock().await = Some(json!(abstraction));
    *state.perp_clearinghouse_response.lock().await =
        Some(frames["perp"]["data"]["clearinghouseState"].clone());
    *state.spot_clearinghouse_response.lock().await =
        Some(frames["spot"]["data"]["spotState"].clone());
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let ExecutionEvent::Account(initial) = rx.recv().await.unwrap() else {
        panic!("expected initial account state");
    };

    let mut invalid = frames[channel].clone();
    if let Some(value) = invalid_value {
        *invalid.pointer_mut(pointer).unwrap() = value;
    } else {
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        invalid
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
    }

    let next_channel = if channel == "perp" { "spot" } else { "perp" };

    state.stream_frames.send(invalid).unwrap();
    state
        .stream_frames
        .send(frames[next_channel].clone())
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("stream must continue after an invalid snapshot")
        .unwrap();

    let ExecutionEvent::Account(account) = event else {
        panic!("expected account state, was {event:?}");
    };

    assert_eq!(account.balances, initial.balances);
    assert_eq!(account.margins, initial.margins);
    assert_ne!(account.event_id, initial.event_id);
    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_unified_account_emits_spot_usdc() {
    let state = TestServerState::default();
    set_unified_account_state(&state).await;
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let account_state = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for account event")
            .expect("channel closed without event");

        if let ExecutionEvent::Account(account_state) = event {
            break account_state;
        }
    };
    assert_unified_usdc(&account_state);

    client.disconnect().await.unwrap();
}

const HYPERLIQUID_TEST_INSTRUMENT: &str = "BTC-USD-PERP.HYPERLIQUID";

fn make_limit_order(id: &str) -> OrderAny {
    OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        ClientOrderId::from(id),
        OrderSide::Buy,
        Quantity::from("0.0001"),
        Price::from("56730.0"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ))
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_inner_error_cleans_up_dispatch_state() {
    // When the exchange accepts the request envelope but rejects the
    // individual order via `statuses[0].error`, the submit-order spawn task
    // must run `cleanup_terminal` on the dispatch state so the context
    // registered at submission time is not left behind. A regression here
    // would leak an order context per failed submission in long-running
    // sessions.
    //
    // The top-level `status="err"` envelope (`reject_next_order`) is
    // intentionally NOT used: `post_action_exec` converts that shape into
    // a request-level `Err` which is left alone because the venue may
    // still have accepted the order (periodic reconciliation resolves it).
    let state = TestServerState::default();
    state.inner_order_error_next.store(true, Ordering::Relaxed);
    // Hold the exchange response so the spawned submit task stays parked in
    // `post_action_exec` while we assert the context was registered. Without
    // the gate the rejection path can run `cleanup_terminal` before the
    // assertion observes the registration, racing the spawn task.
    state.pause_next_exchange.store(true, Ordering::Relaxed);
    let pause_release = state.pause_release.clone();
    let exchange_request_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-SUB-REJ");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    assert!(
        client
            .ws_dispatch_state()
            .lookup_context(&order.client_order_id())
            .is_none(),
        "context should not be registered before submit",
    );

    let cmd = SubmitOrder::from_order(
        &order,
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    // Wait until the mock has received the submit, proving the spawned task is
    // parked at the post await behind the pause. The rejection/cleanup cannot
    // have run yet, so the context registered synchronously inside
    // `submit_order` is deterministically still present here.
    wait_until_async(
        move || {
            let count = exchange_request_count.clone();
            async move { *count.lock().await >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(
        client
            .ws_dispatch_state()
            .lookup_context(&order.client_order_id())
            .is_some(),
        "context should be registered immediately on submit",
    );

    // Release the held response: the spawn task processes the inner error and
    // invokes `cleanup_terminal`. Poll until the context is gone.
    pause_release.notify_one();

    let dispatch = client.ws_dispatch_state().clone();
    let cid = order.client_order_id();
    wait_until_async(
        move || {
            let dispatch = dispatch.clone();
            async move { dispatch.lookup_context(&cid).is_none() }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_ws_post_includes_builder_attribution() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-BUILDER-WS");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let cmd = SubmitOrder::from_order(
        &order,
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    wait_until_async(
        move || {
            let exchange_count = exchange_count.clone();
            async move { *exchange_count.lock().await >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action.lock().await.clone().expect("missing WS action");
    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("order"));
    assert_eq!(
        action
            .get("builder")
            .and_then(|v| v.get("b"))
            .and_then(|v| v.as_str()),
        Some(NAUTILUS_BUILDER_ADDRESS),
    );
    assert_eq!(
        action
            .get("builder")
            .and_then(|v| v.get("f"))
            .and_then(|v| v.as_u64()),
        Some(0),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_ws_post_omits_builder_when_attribution_disabled() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.include_builder_attribution = false;

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-BUILDER-OFF-WS");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let cmd = SubmitOrder::from_order(
        &order,
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    wait_until_async(
        move || {
            let exchange_count = exchange_count.clone();
            async move { *exchange_count.lock().await >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action.lock().await.clone().expect("missing WS action");
    let order = &action["orders"][0];
    let cloid = order
        .get("c")
        .and_then(|v| v.as_str())
        .expect("order should include cloid");

    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("order"));
    assert!(action.get("builder").is_none());
    assert_valid_cloid(cloid);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_marks_pending_modify_before_post_completes() {
    // The pending-modify marker must be visible while the modify post call
    // is still in flight. Otherwise a `CANCELED(old_voi)` arriving via WS
    // during the post window slips past the cancel-before-accept
    // suppression and emits a spurious `OrderCanceled`.
    //
    // Pause the mock server so the spawned action task is held mid-await
    // when we assert. A regression that defers the marker until after the
    // post success path would leave the marker unset under that hold and
    // fail this test.
    let state = TestServerState::default();
    state.pause_next_exchange.store(true, Ordering::Relaxed);
    let pause_release = state.pause_release.clone();
    let exchange_request_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-PRE");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let old_voi = VenueOrderId::from("88888");
    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(cmd).unwrap();

    // Wait until the mock server has actually received the modify request,
    // proving the spawned action task is suspended in `post_action_exec`.
    // Polling state set synchronously by `modify_order` (such as
    // `pending_modify`) would not prove the marker is observable while the
    // post call is in flight: a regression that defers the marker until
    // after the post success path could still pass on a fast runtime.
    wait_until_async(
        move || {
            let count = exchange_request_count.clone();
            async move { *count.lock().await >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        Some(old_voi),
        "marker must be set while the modify post is still in flight",
    );

    pause_release.notify_one();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_success_marks_pending_modify() {
    // After a successful modify action round-trip, the dispatch state must
    // carry a pending-modify marker keyed on `client_order_id` and pointing
    // at the OLD venue order id. The cancel-before-accept branch in dispatch
    // relies on this marker to suppress an early CANCELED(old_voi); a
    // regression here would let the stale cancel leg leak to strategies.
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-OK");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let old_voi = VenueOrderId::from("99999");
    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(cmd).unwrap();

    let dispatch = client.ws_dispatch_state().clone();
    let cid = order.client_order_id();
    wait_until_async(
        move || {
            let dispatch = dispatch.clone();
            async move { dispatch.pending_modify(&cid).is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        client.ws_dispatch_state().pending_modify(&cid),
        Some(old_voi),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::untracked(false)]
#[case::closed_replay(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_stop_replacement_zero_trigger(#[case] replay: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    let cid = ClientOrderId::from("O-MOD-ZERO");
    let old_oid = VenueOrderId::from("12344");
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("1565.3"))
        .trigger_price(Price::from("1550.0"))
        .trigger_type(TriggerType::LastPrice)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let order = accept_order_in_cache(&cache, order, old_oid);

    if replay {
        let dispatch = client.ws_dispatch_state();
        dispatch.register_context(OrderContext::from(&order));
        dispatch.insert_accepted(cid);
        dispatch.record_venue_order_id(cid, old_oid);
    }

    let mut modify = make_modify_cmd(&order, Some(old_oid));
    modify.quantity = None;
    modify.price = None;
    modify.trigger_price = Some(Price::from("1557.5"));
    *state.command_response_override.lock().await = Some(json!({
        "status": "ok", "response": {"type": "modify", "data": {"statuses": ["success"]}}
    }));
    client.modify_order(modify).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let now = get_atomic_clock_realtime().get_time_ns().as_millis();
    let [mut replacement, _] = replaced_order_legs(cid, "B", "1565.3", 12344, 12346, now);
    replacement["order"]["triggerPx"] = json!("0.0");
    replacement["order"]["timestamp"] = json!(now);
    let new_oid = VenueOrderId::from("12346");

    if replay {
        replacement["status"] = json!("canceled");
        replacement["order"]["orderType"] = json!("Stop Limit");
        *state.historical_orders_response.lock().await = Some(json!([replacement]));
        request_user_streams_reconnect(&registry).await;
        let events =
            recv_order_events_until(&mut rx, |event| matches!(event, OrderEventAny::Canceled(_)))
                .await;

        let [
            OrderEventAny::Updated(update),
            OrderEventAny::Canceled(cancel),
        ] = events.as_slice()
        else {
            panic!("unexpected replay events: {events:?}");
        };

        assert_eq!(update.client_order_id, cid);
        assert_eq!(update.venue_order_id, Some(new_oid));
        assert_eq!(update.price, Some(Price::from("1565.3")));
        assert_eq!(update.quantity, order.quantity());
        assert_eq!(update.trigger_price, None);
        assert_eq!(cancel.venue_order_id, Some(new_oid));
    } else {
        replacement["order"]
            .as_object_mut()
            .unwrap()
            .remove("orderType");
        state
            .stream_frames
            .send(order_updates_frame(&[replacement]))
            .unwrap();

        let report = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ExecutionEvent::Report(ExecutionReport::Order(report)) =
                    rx.recv().await.unwrap()
                    && report.venue_order_id == new_oid
                {
                    break report;
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.trigger_price, None);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::basic("1565.3", "1.0", None, false, Some("1557.5"))]
#[case::explicit("1565.3", "1.0", Some(("basic", "1557.6")), false, Some("1557.6"))]
#[case::zero("1565.3", "1.0", Some(("full", "0.0")), false, None)]
#[case::basic_zero("1565.3", "1.0", Some(("basic", "0.0")), false, None)]
#[case::query_zero("1565.3", "1.0", Some(("query", "0.0")), false, None)]
#[case::query_explicit("1565.3", "1.0", Some(("query", "1557.8")), false, Some("1557.8"))]
#[case::different_limit("1565.4", "1.0", None, false, None)]
#[case::different_size("1565.3", "0.8", None, false, None)]
#[case::overlapping("1565.3", "1.0", None, true, None)]
#[case::overlapping_explicit("1565.3", "1.0", Some(("full", "1557.7")), true, Some("1557.7"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_stop_replacement_trigger(
    #[case] limit: &str,
    #[case] size: &str,
    #[case] reported_trigger: Option<(&str, &str)>,
    #[case] overlapping: bool,
    #[case] expected_trigger: Option<&str>,
) {
    let state = TestServerState::default();
    let client_order_id = ClientOrderId::from("O-MOD-STOP");
    let instrument_id = InstrumentId::from("ETH-USD-PERP.HYPERLIQUID");
    let old_oid = VenueOrderId::from("12344");
    let replacement_oid = VenueOrderId::from("12346");
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .trigger_price(Price::from("1550.0"))
        .trigger_type(TriggerType::LastPrice)
        .build();
    let (mut client, mut rx, cache, _) = query_recovery_client(state.clone(), order.clone()).await;
    let order = accept_order_in_cache(&cache, order, old_oid);
    client.ws_dispatch_state().insert_accepted(client_order_id);
    client
        .ws_dispatch_state()
        .record_venue_order_id(client_order_id, old_oid);

    // Both amendments produce the same limit but distinct normalized triggers.
    let triggers = [Some("1557.543"), overlapping.then_some("1557.551")];

    let modifies: Vec<ModifyOrder> = triggers
        .into_iter()
        .flatten()
        .map(|trigger| {
            let mut modify = make_modify_cmd(&order, Some(old_oid));
            modify.quantity = None;
            modify.price = None;
            modify.trigger_price = Some(Price::from(trigger));
            modify
        })
        .collect();

    let pending = OrderPendingUpdate::new(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        client_order_id,
        order.account_id(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(old_oid),
        None,
        Some(modifies[0].command_id),
    );

    let pending_order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    assert_eq!(pending_order.status(), OrderStatus::PendingUpdate);

    for modify in modifies {
        *state.command_response_override.lock().await = Some(json!({
            "status": "ok", "response": {"type": "modify", "data": {"statuses": ["success"]}}
        }));
        client.modify_order(modify).unwrap();
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;
    }

    let [mut replacement, old_cancel] =
        replaced_order_legs(client_order_id, "B", limit, 12344, 12346, 1_700_000_000_002);
    let row = replacement["order"].as_object_mut().unwrap();
    row.remove("tif");
    row.remove("reduceOnly");
    row.remove("orderType");
    row.insert("origSz".into(), json!(size));
    row.insert("sz".into(), json!(size));

    if let Some((source, trigger)) = reported_trigger {
        replacement["order"]["triggerPx"] = json!(trigger);
        if source == "full" {
            replacement["order"]["isMarket"] = json!(true);
            replacement["order"]["tpsl"] = json!("sl");
        }
    }

    let mut updates = Vec::new();

    if let Some(("query", _)) = reported_trigger {
        replacement["order"]["orderType"] = json!("Stop Market");
        *state.frontend_open_orders_response.lock().await = Some(json!([replacement["order"]]));
        let mut cmd = make_status_report_cmd(Some(client_order_id), Some(old_oid));
        cmd.instrument_id = Some(instrument_id);
        let report = client
            .generate_order_status_report(&cmd)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.venue_order_id, replacement_oid);
        assert_eq!(report.trigger_price, expected_trigger.map(Price::from));
    } else {
        updates.push(replacement);
    }

    let mut replay = old_cancel.clone();
    replay["status"] = json!("open");
    let barrier = external_canceled_order(12350, 1_700_000_000_005);
    updates.extend([old_cancel, replay, barrier]);
    state
        .stream_frames
        .send(order_updates_frame(&updates))
        .unwrap();
    let events = recv_order_report(&mut rx, "12350").await;

    let [OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("expected one update, received {events:?}");
    };

    let cached = cache.borrow_mut().update_order(&events[0]).unwrap();
    let context = client
        .ws_dispatch_state()
        .lookup_context(&client_order_id)
        .unwrap();

    if overlapping {
        let [next, cancel] =
            replaced_order_legs(client_order_id, "B", limit, 12346, 12347, 1_700_000_000_006);
        let barrier = external_canceled_order(12351, 1_700_000_000_007);
        state
            .stream_frames
            .send(order_updates_frame(&[next, cancel, barrier]))
            .unwrap();
        let events = recv_order_report(&mut rx, "12351").await;

        let [OrderEventAny::Updated(next)] = events.as_slice() else {
            panic!("expected one more update, received {events:?}");
        };

        assert_eq!(next.client_order_id, client_order_id);
        assert_eq!(next.venue_order_id, Some(VenueOrderId::from("12347")));
        assert_eq!(next.trigger_price, None);
    } else if reported_trigger.is_none() && expected_trigger.is_some() {
        let [mut correction, _] =
            replaced_order_legs(client_order_id, "B", limit, 12344, 12346, 1_700_000_000_006);
        correction["order"]["triggerPx"] = json!("1557.9");
        let barrier = external_canceled_order(12351, 1_700_000_000_007);
        state
            .stream_frames
            .send(order_updates_frame(&[correction, barrier]))
            .unwrap();
        let corrections = recv_order_report(&mut rx, "12351").await;

        let [correction] = corrections.as_slice() else {
            panic!("expected one correction, received {corrections:?}");
        };

        // A strategy can amend after dispatch queues the correction but before the cache applies it.
        let newer = OrderPendingUpdate {
            venue_order_id: Some(replacement_oid),
            event_id: UUID4::new(),
            causation_id: Some(UUID4::new()),
            ..pending
        };

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingUpdate(newer))
            .unwrap();
        let corrected = cache.borrow_mut().update_order(correction).unwrap();
        assert_eq!(corrected.trigger_price(), Some(Price::from("1557.9")));
        assert_eq!(corrected.status(), OrderStatus::PendingUpdate);
    }

    client.disconnect().await.unwrap();

    let action = state.last_exchange_action.lock().await.clone().unwrap();
    let expected_trigger = expected_trigger.map(Price::from);

    let wire_trigger = if overlapping { "1557.6" } else { "1557.5" };

    assert_eq!(action["type"], json!("modify"));
    assert_eq!(action["order"]["p"], json!("1565.3"));
    assert_eq!(
        action["order"]["t"]["trigger"]["triggerPx"],
        json!(wire_trigger)
    );
    assert_eq!(context.trigger_price, cached.trigger_price());
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.venue_order_id, Some(replacement_oid));
    assert_eq!(updated.account_id, order.account_id());
    assert_eq!(updated.instrument_id, instrument_id);
    assert_eq!(updated.quantity, Quantity::from("1.0"));
    assert_eq!(updated.price, None);
    assert_eq!(updated.trigger_price, expected_trigger);
    assert_eq!(cached.client_order_id(), client_order_id);
    assert_eq!(cached.venue_order_id(), Some(replacement_oid));
    assert_eq!(cached.status(), OrderStatus::Accepted);
    assert_eq!(
        cached.trigger_price(),
        expected_trigger.or(order.trigger_price())
    );
    assert_eq!(
        cache.borrow().venue_order_id(&client_order_id),
        Some(&replacement_oid)
    );
    assert!(
        !state
            .info_requests
            .lock()
            .await
            .iter()
            .any(|req| req["type"] == "orderStatus")
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_uses_cached_cloid_target_without_venue_order_id() {
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-CLOID-NO-VOI");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let order = accept_order_in_cache(&cache, order, VenueOrderId::from("112233"));

    client.modify_order(make_modify_cmd(&order, None)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("modify action should have been sent");
    let expected_cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();

    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("modify"));
    assert_eq!(
        action.get("oid").and_then(|v| v.as_str()),
        Some(expected_cloid.as_str()),
    );
    assert_eq!(
        action["order"].get("c").and_then(|v| v.as_str()),
        Some(expected_cloid.as_str()),
    );
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        Some(VenueOrderId::from("112233")),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_denies_cloid_target_before_venue_order_id_known() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;

    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-CLOID-NO-OLD-VOI");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(15),
    )
    .await;
    let count_after_submit = *exchange_count.lock().await;

    client.modify_order(make_modify_cmd(&order, None)).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await;
    assert_eq!(events.len(), 1, "expected one OrderModifyDenied");
    assert_eq!(events[0].0, order.client_order_id());
    assert!(
        events[0].1.contains("cached venue_order_id"),
        "reason: {}",
        events[0].1,
    );
    assert_eq!(*exchange_count.lock().await, count_after_submit);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_falls_back_to_cached_oid_without_cached_cloid() {
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = open_limit_order_in_cache(&cache, "O-MOD-OID-FALLBACK", "765432");
    client.modify_order(make_modify_cmd(&order, None)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("modify action should have been sent");

    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("modify"));
    assert_eq!(action.get("oid").and_then(|v| v.as_u64()), Some(765_432));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_denies_without_venue_id_or_cached_cloid() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;

    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-NO-TARGET");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.modify_order(make_modify_cmd(&order, None)).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await;
    assert_eq!(events.len(), 1, "expected one OrderModifyDenied");
    assert_eq!(events[0].0, order.client_order_id());
    assert!(
        events[0].1.contains("unique cached CLOID"),
        "reason: {}",
        events[0].1,
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_rejection_does_not_mark_pending_modify() {
    // A rejected modify (post error branch) must leave no marker, so that a
    // later legitimate CANCELED for the same `client_order_id` is not
    // wrongly suppressed by the cancel-before-accept branch.
    let state = TestServerState::default();
    state.reject_next_order.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state).await;

    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-REJ");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let old_voi = VenueOrderId::from("77777");
    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(cmd).unwrap();

    // Wait for the spawn task to drain fully so we know the action round-trip
    // AND the client's response-handling continuation have both run. Only
    // then is a negative assertion on the marker meaningful: asserting
    // earlier could race past the rejection branch and silently accept a
    // bug that erroneously set the marker on failure.
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(15),
    )
    .await;

    assert!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id())
            .is_none(),
        "failed modify must not leave a pending-modify marker",
    );

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyRejected).await;
    assert_eq!(
        events,
        vec![(
            order.client_order_id(),
            "Order rejected: insufficient margin".to_string()
        )]
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_inner_error_clears_pending_modify() {
    // The exchange returned status="ok" but the inner statuses[0] carries an
    // error object. The marker is set before the post await, so the
    // extract_inner_error branch must clear it; otherwise a later legitimate
    // CANCELED for the same client_order_id is wrongly suppressed.
    let state = TestServerState::default();
    state.inner_order_error_next.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state).await;

    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-INNER-ERR");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let old_voi = VenueOrderId::from("66666");
    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(cmd).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(15),
    )
    .await;

    assert!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id())
            .is_none(),
        "inner-error modify must not leave a pending-modify marker",
    );

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyRejected).await;
    assert_eq!(
        events,
        vec![(
            order.client_order_id(),
            "Order rejected: insufficient margin".to_string()
        )]
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_post_error_preserves_pending_modify() {
    let state = TestServerState::default();
    state.fail_next_exchange.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state).await;

    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-MOD-TRANSPORT");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let old_voi = VenueOrderId::from("55555");
    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(cmd).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyRejected).await;
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        Some(old_voi)
    );
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify_target_qty(&order.client_order_id()),
        Some(Quantity::from("0.0002"))
    );
    assert!(events.is_empty());

    client.disconnect().await.unwrap();
}

async fn run_report_task<T>(task: ExecutionReportTask<T>) -> anyhow::Result<T> {
    let core_thread = std::thread::current().id();
    tokio::spawn(async move {
        assert_ne!(std::thread::current().id(), core_thread);
        task.collection.await;
    })
    .await
    .unwrap();

    (task.finish)()
}

async fn generate_order_report(
    client: &HyperliquidExecutionClient,
    cmd: &GenerateOrderStatusReport,
    worker: bool,
) -> anyhow::Result<Option<OrderStatusReport>> {
    if worker {
        run_report_task(client.generate_order_status_report_task(cmd).unwrap()).await
    } else {
        client.generate_order_status_report(cmd).await
    }
}

async fn generate_order_reports(
    client: &HyperliquidExecutionClient,
    cmd: &GenerateOrderStatusReports,
    worker: bool,
) -> anyhow::Result<Vec<OrderStatusReport>> {
    if worker {
        run_report_task(client.generate_order_status_reports_task(cmd).unwrap()).await
    } else {
        client.generate_order_status_reports(cmd).await
    }
}

async fn generate_fills(
    client: &HyperliquidExecutionClient,
    cmd: GenerateFillReports,
    worker: bool,
) -> anyhow::Result<Vec<FillReport>> {
    if worker {
        run_report_task(client.generate_fill_reports_task(&cmd).unwrap()).await
    } else {
        client.generate_fill_reports(cmd).await
    }
}

fn make_status_report_cmd(
    client_order_id: Option<ClientOrderId>,
    venue_order_id: Option<VenueOrderId>,
) -> GenerateOrderStatusReport {
    GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)),
        client_order_id,
        venue_order_id,
        params: None,
        correlation_id: None,
        causation_id: None,
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_requires_identifier(
    #[values(false, true)] worker: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(None, None);
    let report = generate_order_report(&client, &cmd, worker).await.unwrap();
    assert!(report.is_none());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_returns_open_order_by_cloid(
    #[values(false, true)] worker: bool,
) {
    let coid = ClientOrderId::new("O-20240101-000001");
    let cloid_hex = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([{
        "coin": "BTC",
        "side": "B",
        "limitPx": "95000.0",
        "sz": "0.1",
        "oid": 111_111,
        "timestamp": 1_700_000_000_000_u64,
        "origSz": "0.1",
        "cloid": cloid_hex,
    }]));
    let addr = start_mock_server(state).await;

    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(Some(coid), Some(VenueOrderId::from("111111")));
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .expect("cloid-open lookup should resolve the live order");

    assert_eq!(report.client_order_id, Some(coid));
    assert_eq!(report.venue_order_id, VenueOrderId::from("111111"));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_terminal_oid_fallback_returns_report(
    #[values(false, true)] worker: bool,
) {
    // Live order no longer in frontendOpenOrders (cloid-open miss), oid fallback
    // finds the terminal record. The returned report carries the API-reported
    // cloid (as hex) on `client_order_id`; downstream Python resolver remaps
    // it to the logical identifier.
    let coid = ClientOrderId::new("O-20240101-000002");
    let cloid_hex = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 222_222,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.1",
                "cloid": cloid_hex,
            },
            "status": "canceled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(Some(coid), Some(VenueOrderId::from("222222")));
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .expect("terminal oid match should be returned");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.venue_order_id, VenueOrderId::from("222222"));
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::new(cloid_hex.as_str())),
        "report preserves the API-reported cloid for downstream resolution",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cloid_miss(false)]
#[case::cloid_error(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_order_status_report_without_oid_returns_closed_order_by_cloid(
    #[case] transport_error: bool,
    #[values(false, true)] worker: bool,
) {
    let coid = ClientOrderId::new("O-20240101-000007");
    let cloid = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    let mut closed = historical_order("BTC", 222_227);
    closed["order"]["cloid"] = json!(cloid);
    closed["order"]["tif"] = json!("Ioc");
    *state.order_status_response.lock().await = Some(json!({"status": "order", "order": closed}));

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.max_retries = 0;
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();
    if transport_error {
        state
            .fail_frontend_open_orders_count
            .store(100, Ordering::Relaxed);
    }

    let cmd = make_status_report_cmd(Some(coid), None);
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.venue_order_id, VenueOrderId::from("222227"));
    assert_eq!(report.client_order_id, Some(coid));
    assert_eq!(report.quantity, Quantity::from("0.10000"));
    assert_eq!(report.filled_qty, Quantity::from("0.10000"));
    let requests = state.info_requests.lock().await;
    let status_requests: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "orderStatus")
        .collect();
    assert_eq!(status_requests.len(), 1);
    assert_eq!(status_requests[0]["oid"], json!(cloid));
    assert!(requests.iter().all(|r| r["type"] != "userFills"));
    drop(requests);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cloid_miss(false)]
#[case::cloid_error(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_order_status_report_uses_cached_oid(
    #[case] cloid_error: bool,
    #[values(false, true)] worker: bool,
) {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await =
        Some(json!({"status": "order", "order": historical_order("BTC", 101)}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    let order = open_limit_order_in_cache(&cache, "O-REPORT-CACHED", "101");

    if cloid_error {
        let mut row = frontend_order("NOCOIN", 202);
        row["cloid"] = json!(Cloid::from_client_order_id(order.client_order_id()).to_hex());
        *state.frontend_open_orders_response.lock().await = Some(json!([row]));
    }

    state.info_requests.lock().await.clear();
    let cmd = make_status_report_cmd(Some(order.client_order_id()), None);
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .unwrap();
    let requests = state.info_requests.lock().await;
    let oid_queries: Vec<_> = requests
        .iter()
        .filter(|request| request["type"] == "orderStatus")
        .map(|request| request["oid"].clone())
        .collect();
    assert_eq!(oid_queries, vec![json!(101)]);
    assert_eq!(report.venue_order_id, VenueOrderId::from("101"));
    assert_eq!(report.client_order_id, Some(order.client_order_id()));
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.quantity, Quantity::from("0.1"));
    assert_eq!(report.filled_qty, Quantity::from("0.1"));
    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_terminal_mismatched_cloid_still_returned(
    #[values(false, true)] worker: bool,
) {
    // A cloid mismatch no longer short-circuits the order-status request. The downstream
    // Python resolver uses venue_order_id to rebind the report to the
    // correct logical client_order_id, so the HTTP client forwards the API
    // response as-is.
    let coid = ClientOrderId::new("O-20240101-000003");
    let other_coid_hex =
        Cloid::from_client_order_id(ClientOrderId::new("O-SOMETHING-ELSE")).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 333_333,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.1",
                "cloid": other_coid_hex,
            },
            "status": "canceled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(Some(coid), Some(VenueOrderId::from("333333")));
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .expect("order-status lookup must forward valid oid matches regardless of cloid");
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.venue_order_id, VenueOrderId::from("333333"));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_terminal_missing_cloid_trusts_oid(
    #[values(false, true)] worker: bool,
) {
    // Orders placed without a cloid (or external/synthetic orders the engine
    // reconciled from the venue) have no cloid on the API response. The
    // order-status lookup must still surface the oid match so downstream reconciliation
    // can resolve the logical client_order_id by venue_order_id.
    let coid = ClientOrderId::new("O-20240101-000004");

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 444_444,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.1",
            },
            "status": "filled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(Some(coid), Some(VenueOrderId::from("444444")));
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .expect("oid match with no cloid on response should still resolve");
    assert_eq!(report.order_status, OrderStatus::Filled);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_oid_only_returns_terminal(
    #[values(false, true)] worker: bool,
) {
    // When only venue_order_id is supplied, the order-status lookup must still surface a
    // terminal report (no cloid validation applies without a coid to check).
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 555_555,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.1",
            },
            "status": "canceled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(None, Some(VenueOrderId::from("555555")));
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .expect("terminal report without cloid guard should be returned");
    assert_eq!(report.order_status, OrderStatus::Canceled);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_suppresses_old_leg_cancel_during_modify(
    #[values(false, true)] worker: bool,
) {
    // Stale evidence must defer resolution, since Ok(None) proves absence to reconciliation.
    let old_voi = VenueOrderId::from("770001");

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 770_001,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.001",
            },
            "status": "canceled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-GEN-MODIFY-CANCEL");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let coid = order.client_order_id();

    let modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        coid,
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.modify_order(modify).unwrap();

    let dispatch = client.ws_dispatch_state().clone();
    wait_until_async(
        move || {
            let dispatch = dispatch.clone();
            async move { dispatch.pending_modify(&coid).is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let cmd = make_status_report_cmd(Some(coid), Some(old_voi));
    let error = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("order status report for superseded leg on {coid}"),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_forwards_old_leg_fill_during_modify(
    #[values(false, true)] worker: bool,
) {
    // The suppression must stay narrow: a Filled on the old leg during a modify
    // is still returned so reconciliation can recover a dropped fill.
    let old_voi = VenueOrderId::from("770002");

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 770_002,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.001",
            },
            "status": "filled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let order = make_limit_order("O-GEN-MODIFY-FILL");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let coid = order.client_order_id();

    let modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        coid,
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.modify_order(modify).unwrap();

    let dispatch = client.ws_dispatch_state().clone();
    wait_until_async(
        move || {
            let dispatch = dispatch.clone();
            async move { dispatch.pending_modify(&coid).is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    let cmd = make_status_report_cmd(Some(coid), Some(old_voi));
    let report = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap()
        .expect("a fill on the old leg during a modify must be forwarded");
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.venue_order_id, old_voi);

    client.disconnect().await.unwrap();
}

fn make_cancel_entry(coid: ClientOrderId, voi: VenueOrderId) -> CancelOrder {
    CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        coid,
        Some(voi),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    )
}

async fn drain_settled_events(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<ExecutionEvent> {
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(15),
    )
    .await;

    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

async fn drain_command_refusals(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    event_type: OrderEventType,
) -> Vec<(ClientOrderId, String)> {
    drain_settled_events(client, rx)
        .await
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) if event.event_type() == event_type => event
                .message()
                .map(|reason| (event.client_order_id(), reason.to_string())),
            _ => None,
        })
        .collect()
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_orders_per_item_error_emits_cancel_rejected() {
    // Exchange returns top-level ok but the second cancel fails inline. The
    // client must emit OrderCancelRejected for the failing entry only.
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": [
                    "success",
                    {"error": "Order was never placed, already canceled, or filled."}
                ]
            }
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let ok_coid = ClientOrderId::new("O-BATCH-OK");
    let fail_coid = ClientOrderId::new("O-BATCH-FAIL");

    let batch = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        vec![
            make_cancel_entry(ok_coid, VenueOrderId::from("100")),
            make_cancel_entry(fail_coid, VenueOrderId::from("101")),
        ],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.batch_cancel_orders(batch).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert_eq!(
        events.len(),
        1,
        "only the failing cancel should be rejected"
    );
    assert_eq!(events[0].0, fail_coid);
    assert!(events[0].1.contains("already canceled"));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_orders_short_statuses_emit_no_cancel_rejected() {
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": ["success"]
            }
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let coid_a = ClientOrderId::new("O-BATCH-SHORT-A");
    let coid_b = ClientOrderId::new("O-BATCH-SHORT-B");
    let batch = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        vec![
            make_cancel_entry(coid_a, VenueOrderId::from("150")),
            make_cancel_entry(coid_b, VenueOrderId::from("151")),
        ],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.batch_cancel_orders(batch).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert!(
        events.is_empty(),
        "short status arrays are ambiguous and should not reject individual cancels: {events:?}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_orders_post_error_emits_no_cancel_rejected() {
    // A whole request failure gives no per-order venue evidence.
    let state = TestServerState::default();
    state.fail_next_exchange.store(true, Ordering::Relaxed);

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let coid_a = ClientOrderId::new("O-BATCH-A");
    let coid_b = ClientOrderId::new("O-BATCH-B");
    let batch = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        vec![
            make_cancel_entry(coid_a, VenueOrderId::from("200")),
            make_cancel_entry(coid_b, VenueOrderId::from("201")),
        ],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.batch_cancel_orders(batch).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert!(
        events.is_empty(),
        "whole-request cancel failure should remain unresolved: {events:?}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_orders_missing_asset_index_denies_only_invalid_entry() {
    // No trading action should happen for an entry whose instrument symbol
    // is unknown. The valid entry should still dispatch.
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let known_coid = ClientOrderId::new("O-BATCH-KNOWN");
    let unknown_coid = ClientOrderId::new("O-BATCH-UNKNOWN");
    let unknown_entry = CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from("NOPE-USD-PERP.HYPERLIQUID"),
        unknown_coid,
        Some(VenueOrderId::from("301")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    let batch = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        vec![
            make_cancel_entry(known_coid, VenueOrderId::from("300")),
            unknown_entry,
        ],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.batch_cancel_orders(batch).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelDenied).await;
    assert_eq!(
        events,
        vec![(
            unknown_coid,
            "Asset index not found for symbol NOPE-USD-PERP".to_string()
        )]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_orders_invalid_venue_id_denies_only_invalid_entry() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let valid_coid = ClientOrderId::new("O-BATCH-VALID-VOI");
    let invalid_coid = ClientOrderId::new("O-BATCH-BAD-VOI");
    let invalid_entry = CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        invalid_coid,
        Some(VenueOrderId::from("bad-venue-order-id")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    let batch = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        vec![
            make_cancel_entry(valid_coid, VenueOrderId::from("310")),
            invalid_entry,
        ],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.batch_cancel_orders(batch).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelDenied).await;
    assert_eq!(
        events,
        vec![(invalid_coid, "Invalid venue order ID format".to_string())]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    let action = state
        .last_exchange_action
        .lock()
        .await
        .clone()
        .expect("missing cancel action");
    assert_eq!(action.get("type").and_then(|v| v.as_str()), Some("cancel"));
    assert_eq!(action["cancels"].as_array().unwrap().len(), 1);
    assert_eq!(
        action["cancels"][0].get("o").and_then(|v| v.as_u64()),
        Some(310)
    );

    client.disconnect().await.unwrap();
}

// Transitions a LIMIT order from INITIALIZED -> SUBMITTED -> ACCEPTED so
// the cache routes it through `orders_open`, where `cancel_all_orders`
// looks for candidates.
fn open_limit_order_in_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: &str,
    venue_order_id: &str,
) -> OrderAny {
    let order = make_limit_order(client_order_id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .expect("add order");

    accept_order_in_cache(cache, order, VenueOrderId::from(venue_order_id))
}

fn accept_order_in_cache(
    cache: &Rc<RefCell<Cache>>,
    mut order: OrderAny,
    venue_order_id: VenueOrderId,
) -> OrderAny {
    let account_id = AccountId::from("HYPERLIQUID-001");
    let submitted = OrderSubmitted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .expect("submitted transition");

    let accepted = OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    );
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .expect("accepted transition");

    order
}

fn make_cancel_all_cmd(instrument_id: &str, side: OrderSide) -> CancelAllOrders {
    CancelAllOrders::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(instrument_id),
        Some(side),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    )
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_per_item_error_emits_cancel_rejected() {
    // Exchange returns top-level ok but one of the two inline cancel statuses
    // is a MissingOrder error. The exec client must emit OrderCancelRejected
    // for the failing entry only.
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": [
                    "success",
                    {"error": "Order was never placed, already canceled, or filled. MissingOrder"}
                ]
            }
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let ok_order = open_limit_order_in_cache(&cache, "O-CA-OK", "700");
    let fail_order = open_limit_order_in_cache(&cache, "O-CA-FAIL", "701");

    client
        .cancel_all_orders(make_cancel_all_cmd(
            HYPERLIQUID_TEST_INSTRUMENT,
            OrderSide::Buy,
        ))
        .unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert_eq!(
        events.len(),
        1,
        "only the failing cancel inside the batch should be rejected",
    );

    let (rejected_coid, _) = &events[0];
    assert!(
        *rejected_coid == ok_order.client_order_id()
            || *rejected_coid == fail_order.client_order_id(),
        "rejected coid must correspond to one of the open orders",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_short_statuses_emit_no_cancel_rejected() {
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": ["success"]
            }
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let _order_a = open_limit_order_in_cache(&cache, "O-CA-SHORT-A", "750");
    let _order_b = open_limit_order_in_cache(&cache, "O-CA-SHORT-B", "751");

    client
        .cancel_all_orders(make_cancel_all_cmd(
            HYPERLIQUID_TEST_INSTRUMENT,
            OrderSide::Buy,
        ))
        .unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert!(
        events.is_empty(),
        "short status arrays are ambiguous and should not reject open orders: {events:?}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_post_error_emits_no_cancel_rejected() {
    // A whole request failure gives no per-order venue evidence.
    let state = TestServerState::default();
    state.fail_next_exchange.store(true, Ordering::Relaxed);

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let _a = open_limit_order_in_cache(&cache, "O-CA-A", "800");
    let _b = open_limit_order_in_cache(&cache, "O-CA-B", "801");

    client
        .cancel_all_orders(make_cancel_all_cmd(
            HYPERLIQUID_TEST_INSTRUMENT,
            OrderSide::Buy,
        ))
        .unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert!(
        events.is_empty(),
        "whole-request cancel-all failure should remain unresolved: {events:?}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_missing_asset_index_denies_each_order() {
    // Instrument symbol is not registered with the asset-index map, so
    // no trading action happens.
    const UNKNOWN_INSTRUMENT: &str = "NOPE-USD-PERP.HYPERLIQUID";
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    // Build orders on the unknown instrument so orders_open returns them but
    // asset lookup fails.
    let unknown_id = InstrumentId::from(UNKNOWN_INSTRUMENT);
    let a_coid = ClientOrderId::new("O-CA-X");
    let b_coid = ClientOrderId::new("O-CA-Y");
    for (coid, voi) in [(a_coid, "900"), (b_coid, "901")] {
        let account_id = AccountId::from("HYPERLIQUID-001");
        let mut order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            unknown_id,
            coid,
            OrderSide::Buy,
            Quantity::from("0.0001"),
            Price::from("56730.0"),
            TimeInForce::Gtc,
            None,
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
            UUID4::new(),
            UnixNanos::default(),
        ));

        let submitted = OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        order = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();

        let accepted = OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from(voi),
            account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        );
        let _order = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
    }

    client
        .cancel_all_orders(make_cancel_all_cmd(UNKNOWN_INSTRUMENT, OrderSide::Buy))
        .unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelDenied).await;
    assert_eq!(
        events,
        vec![
            (
                a_coid,
                "Asset index not found for symbol NOPE-USD-PERP".to_string()
            ),
            (
                b_coid,
                "Asset index not found for symbol NOPE-USD-PERP".to_string()
            )
        ]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_order_post_error_emits_no_cancel_rejected() {
    // A single cancel post failure gives no per-order venue evidence.
    let state = TestServerState::default();
    state.fail_next_exchange.store(true, Ordering::Relaxed);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let coid = ClientOrderId::new("O-CANCEL-POST-FAIL");
    let cmd = CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        coid,
        Some(VenueOrderId::from("776")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.cancel_order(cmd).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert!(
        events.is_empty(),
        "ambiguous single cancel failure should remain unresolved: {events:?}",
    );
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_order_missing_asset_index_emits_cancel_denied() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let cmd = CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from("NOPE-USD-PERP.HYPERLIQUID"),
        ClientOrderId::new("O-CANCEL-UNKNOWN-ASSET"),
        Some(VenueOrderId::from("777")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.cancel_order(cmd).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelDenied).await;
    assert_eq!(
        events,
        vec![(
            ClientOrderId::new("O-CANCEL-UNKNOWN-ASSET"),
            "Asset index not found for symbol NOPE-USD-PERP".to_string()
        )]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_order_invalid_venue_id_emits_cancel_denied() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let cmd = CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        ClientOrderId::new("O-CANCEL-BAD-VOI"),
        Some(VenueOrderId::from("bad-venue-order-id")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.cancel_order(cmd).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelDenied).await;
    assert_eq!(
        events,
        vec![(
            ClientOrderId::new("O-CANCEL-BAD-VOI"),
            "Invalid venue order ID format".to_string()
        )]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_order_missing_emits_cancel_rejected() {
    // TC-E44: cancelling an order the venue has already finalized must emit
    // `OrderCancelRejected` (not `OrderDenied`). The mock returns a per-item
    // "MissingOrder" status wrapped in a top-level ok response.
    let state = TestServerState::default();
    *state.cancel_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "cancel",
            "data": {
                "statuses": [
                    {"error": "Order was never placed, already canceled, or filled. MissingOrder"}
                ]
            }
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let coid = ClientOrderId::new("O-CANCEL-GONE");
    let cmd = CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        coid,
        Some(VenueOrderId::from("777")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.cancel_order(cmd).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::CancelRejected).await;
    assert_eq!(
        events.len(),
        1,
        "a MissingOrder cancel must emit exactly one OrderCancelRejected event",
    );
    assert_eq!(events[0].0, coid);
    assert!(
        events[0].1.to_lowercase().contains("missingorder")
            || events[0].1.contains("already canceled"),
        "reason should explain why the cancel failed: {}",
        events[0].1,
    );

    client.disconnect().await.unwrap();
}

async fn drain_order_status_reports(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<OrderStatusReport> {
    drain_settled_events(client, rx)
        .await
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => Some(*report),
            _ => None,
        })
        .collect()
}

fn make_query_order_cmd(
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
) -> QueryOrder {
    QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        client_order_id,
        venue_order_id,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    )
}

fn query_recovery_order() -> OrderAny {
    let mut order = query_recovery_submitted_order();
    let account_id = AccountId::from("HYPERLIQUID-001");
    order
        .apply(OrderEventAny::Accepted(OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from("900029"),
            account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        )))
        .unwrap();
    order
}

fn query_pending_cancel_order() -> OrderAny {
    let mut order = query_recovery_order();
    let ts = UnixNanos::from(1_700_000_000_000_000_000);
    order
        .apply(OrderEventAny::PendingCancel(OrderPendingCancel::new(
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
        )))
        .unwrap();
    order
}

fn query_cancel_fill(order: &OrderAny) -> FillReport {
    let ts = UnixNanos::from(1_700_000_001_000_000_000);

    FillReport::new(
        order.account_id().unwrap(),
        order.instrument_id(),
        order.venue_order_id().unwrap(),
        TradeId::from("T-CANCEL-BEFORE-FILL"),
        order.order_side(),
        Quantity::from("0.00040"),
        Price::from("90600.0"),
        Money::from("0.010 USDC"),
        LiquiditySide::Maker,
        Some(order.client_order_id()),
        None,
        ts,
        ts,
        None,
    )
}

fn query_recovery_submitted_order() -> OrderAny {
    let mut init = OrderInitialized::from(&make_limit_order("O-QUERY-RECOVER"));
    init.quantity = Quantity::from("0.00100");
    init.price = Some(Price::from("92000.00"));
    let mut order = OrderAny::from_events(vec![OrderEventAny::Initialized(init)]).unwrap();
    let account_id = AccountId::from("HYPERLIQUID-001");
    order
        .apply(OrderEventAny::Submitted(OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )))
        .unwrap();
    order
}

fn query_recovery_fills() -> Value {
    serde_json::from_str(include_str!("../../test_data/http_query_order_fills.json")).unwrap()
}

async fn query_recovery_state() -> TestServerState {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order", "order": {
            "order": {"coin": "BTC", "side": "B", "limitPx": "92000", "sz": "0",
                "origSz": "0.001", "oid": 900_029, "timestamp": 1_700_000_000_000_u64},
            "status": "filled", "statusTimestamp": 1_700_000_002_000_u64
        }
    }));
    *state.user_fills_response.lock().await = Some(query_recovery_fills());
    state
}

fn apply_query_events(
    engine: &mut ExecutionEngine,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<FillReport> {
    let mut fills = Vec::new();

    while let Ok(event) = rx.try_recv() {
        match event {
            ExecutionEvent::Report(report) => {
                if let ExecutionReport::Fill(fill) = &report {
                    fills.push((**fill).clone());
                }

                engine.reconcile_execution_report(&report);
            }
            ExecutionEvent::Order(event) => engine.process(&event),
            _ => {}
        }
    }

    fills
}

#[rstest]
#[case::actual("plain", "0.010", "USDC", "-0.002", "USDC", vec!["0.008 USDC"])]
#[case::duplicates("duplicate", "0.010", "USDC", "-0.002", "USDC", vec!["0.008 USDC"])]
#[case::capped("capped", "0.010", "USDC", "-0.002", "USDC", vec!["0.008 USDC"])]
#[case::zero("plain", "0", "USDC", "0", "USDC", vec!["0 USDC"])]
#[case::different_currencies("plain", "0.010", "USDC", "-0.000002", "BTC", vec!["0.010 USDC", "-0.000002 BTC"])]
#[case::cloid("cloid", "0.010", "USDC", "-0.002", "USDC", vec!["0.008 USDC"])]
#[case::fill_cloid("fill_cloid", "0.010", "USDC", "-0.002", "USDC", vec!["0.008 USDC"])]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_recovers_actual_fills_in_engine(
    #[case] history: &str,
    #[case] fee_a: &str,
    #[case] token_a: &str,
    #[case] fee_b: &str,
    #[case] token_b: &str,
    #[case] commissions: Vec<&str>,
) {
    let state = query_recovery_state().await;
    let mut fills = query_recovery_fills();
    fills[0]["fee"] = json!(fee_a);
    fills[0]["feeToken"] = json!(token_a);
    fills[1]["fee"] = json!(fee_b);
    fills[1]["feeToken"] = json!(token_b);
    if fee_a == "0" {
        fills[0].as_object_mut().unwrap().remove("builderFee");
    }

    match history {
        "duplicate" => {
            let replay = fills[0].clone();
            fills.as_array_mut().unwrap().push(replay);
        }
        "capped" => {
            let rows = fills.as_array_mut().unwrap();
            rows.resize(2000, user_fill("ETH", 123));
        }
        "cloid" => {
            state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["cloid"] = json!(
                Cloid::from_client_order_id(query_recovery_order().client_order_id()).to_hex()
            );
        }
        "fill_cloid" => {
            let cloid =
                Cloid::from_client_order_id(query_recovery_order().client_order_id()).to_hex();
            fills[1]["cloid"] = json!(format!("0x{}", cloid[2..].to_uppercase()));
        }
        _ => {}
    }

    fills.as_array_mut().unwrap().reverse();
    *state.user_fills_response.lock().await = Some(fills);
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state.clone(), order).await;
    let expected_commissions: Vec<_> = commissions.into_iter().map(Money::from).collect();
    let fees = [
        (
            Money::from(format!("{fee_a} {token_a}").as_str()),
            Currency::USD(),
        ),
        (
            Money::from(format!("{fee_b} {token_b}").as_str()),
            Currency::USD(),
        ),
    ];

    for pass in 0..2 {
        client
            .query_order(make_query_order_cmd(
                coid,
                Some(VenueOrderId::from("900029")),
            ))
            .unwrap();
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;
        let reports = apply_query_events(&mut engine, &mut rx);
        assert_eq!(reports.len(), if pass == 0 { 2 } else { 0 });
        assert_query_recovery_cache(&cache.borrow(), coid, &expected_commissions, fees);
    }

    let mut replay = json!({"channel": "user", "data": {"fills": query_recovery_fills()}});
    let rows = replay["data"]["fills"].as_array_mut().unwrap();
    rows[0]["fee"] = json!(fee_a);
    rows[0]["feeToken"] = json!(token_a);
    rows[1]["fee"] = json!(fee_b);
    rows[1]["feeToken"] = json!(token_b);
    state.stream_frames.send(replay).unwrap();
    apply_query_stream_fills(&mut engine, &mut rx, 2).await;
    assert_query_recovery_cache(&cache.borrow(), coid, &expected_commissions, fees);
    let requests = state.info_requests.lock().await;
    let history_requests: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "userFills")
        .collect();
    assert_eq!(history_requests.len(), 1);
    assert_eq!(history_requests[0]["aggregateByTime"], json!(false));
    assert_eq!(
        history_requests[0]["user"],
        requests
            .iter()
            .find(|r| r["type"] == "orderStatus")
            .unwrap()["user"]
    );
    drop(requests);
    client.disconnect().await.unwrap();
}

async fn query_recovery_client(
    state: TestServerState,
    order: OrderAny,
) -> (
    HyperliquidExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    ExecutionEngine,
) {
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let coid = order.client_order_id();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let dispatch = client.ws_dispatch_state();
    dispatch.register_context(OrderContext::from(&order));
    if let Some(venue_order_id) = order.venue_order_id() {
        cache
            .borrow_mut()
            .add_venue_order_id(&coid, &venue_order_id, false)
            .unwrap();
        dispatch.record_venue_order_id(coid, venue_order_id);
    }

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let engine = ExecutionEngine::new(clock, cache.clone(), None);
    (client, rx, cache, engine)
}

fn assert_query_recovery_cache(
    cache: &Cache,
    coid: ClientOrderId,
    commissions: &[Money],
    fees: [(Money, Currency); 2],
) {
    let order = cache.order(&coid).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity(), Quantity::from("0.00100"));
    assert_eq!(order.filled_qty(), Quantity::from("0.00100"));
    assert_eq!(order.avg_px(), Some(dec!(90600)));
    assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("900029")));
    assert_eq!(order.trade_ids().len(), 2);
    assert_eq!(order.commissions().len(), commissions.len());

    for commission in commissions {
        assert_eq!(
            order.commissions().get(&commission.currency),
            Some(commission)
        );
    }

    let fills: Vec<_> = order
        .events()
        .into_iter()
        .filter_map(|e| {
            if let OrderEventAny::Filled(fill) = e {
                Some(fill)
            } else {
                None
            }
        })
        .collect();

    assert_eq!(fills.len(), 2);
    let rows = query_recovery_fills();

    for (i, (qty, px, (fee, currency), liquidity)) in [
        ("0.00040", "90000.00", fees[0], LiquiditySide::Taker),
        ("0.00060", "91000.00", fees[1], LiquiditySide::Maker),
    ]
    .into_iter()
    .enumerate()
    {
        let fill = fills[i];
        let raw: HyperliquidFill = serde_json::from_value(rows[i].clone()).unwrap();
        assert_eq!(
            fill.trade_id,
            make_fill_trade_id(
                &raw.hash,
                raw.oid,
                raw.px,
                raw.sz,
                raw.time,
                raw.start_position
            )
        );
        assert_eq!(fill.trader_id, order.trader_id());
        assert_eq!(fill.strategy_id, order.strategy_id());
        assert_eq!(fill.instrument_id, order.instrument_id());
        assert_eq!(fill.client_order_id, coid);
        assert_eq!(fill.venue_order_id, VenueOrderId::from("900029"));
        assert_eq!(fill.account_id, AccountId::from("HYPERLIQUID-001"));
        assert_eq!(fill.order_side, OrderSide::Buy);
        assert_eq!(fill.order_type, OrderType::Limit);
        assert_eq!(fill.last_qty, Quantity::from(qty));
        assert_eq!(fill.last_px, Price::from(px));
        assert_eq!(fill.currency, currency);
        assert_eq!(fill.liquidity_side, liquidity);
        assert_eq!(fill.commission, Some(fee));
        assert_eq!(fill.ts_event, UnixNanos::from(raw.time * 1_000_000));
    }

    let positions = cache.positions_open(None, Some(&order.instrument_id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Long);
    assert_eq!(positions[0].quantity, Quantity::from("0.00100"));
    assert_eq!(
        positions[0]
            .avg_px_open
            .round_dp(u32::from(positions[0].price_precision)),
        dec!(90600)
    );
    let mut actual = positions[0].commissions();
    let mut expected = commissions.to_vec();
    actual.sort_by_key(|m| m.currency.code);
    expected.sort_by_key(|m| m.currency.code);
    assert_eq!(actual, expected);
}

async fn apply_query_stream_fills(
    engine: &mut ExecutionEngine,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    count: usize,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut received = 0;
        while received < count {
            let event = rx.recv().await.unwrap();
            match event {
                ExecutionEvent::Report(report) => {
                    if matches!(report, ExecutionReport::Fill(_)) {
                        received += 1;
                    }

                    engine.reconcile_execution_report(&report);
                }
                ExecutionEvent::Order(event) => {
                    if matches!(event, OrderEventAny::Filled(_)) {
                        received += 1;
                    }

                    engine.process(&event);
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
}

#[rstest]
#[case::external_stream(false)]
#[case::tracked_stream(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_fill_during_history_collection_books_once(#[case] tracked: bool) {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let coid = order.client_order_id();

    let fees = [
        (
            Money::from("0.010 USDC"),
            if tracked {
                Currency::USDC()
            } else {
                Currency::USD()
            },
        ),
        (Money::from("-0.002 USDC"), Currency::USD()),
    ];

    let (mut client, mut rx, cache, mut engine) =
        query_recovery_client(state.clone(), order.clone()).await;

    if tracked {
        let accepted =
            queue_query_recovery_acceptance(&state, &client, &cache, &mut engine, &mut rx).await;
        engine.process(&OrderEventAny::Accepted(accepted));
        assert_eq!(
            cache.borrow().order(&coid).unwrap().status(),
            OrderStatus::Accepted
        );
    }

    state.pause_next_user_fills.store(true, Ordering::Release);
    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900029")),
        ))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    let mut streamed = query_recovery_fills()[0].clone();
    if tracked {
        streamed["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
    }

    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [streamed]}}))
        .unwrap();
    apply_query_stream_fills(&mut engine, &mut rx, 1).await;
    assert_eq!(
        cache.borrow().order(&coid).unwrap().filled_qty(),
        Quantity::from("0.00040")
    );

    if tracked {
        wait_until_async(
            || async {
                client.ws_dispatch_state().previous_filled_qty(&coid)
                    == Some(Quantity::from("0.00040"))
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            client.ws_dispatch_state().previous_filled_qty(&coid),
            Some(Quantity::from("0.00040"))
        );
    }

    state.info_release.notify_one();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let recovered = apply_query_events(&mut engine, &mut rx);
    assert_eq!(recovered.len(), 2);
    assert_query_recovery_cache(&cache.borrow(), coid, &[Money::from("0.008 USDC")], fees);

    if tracked {
        assert_eq!(
            client.ws_dispatch_state().previous_filled_qty(&coid),
            Some(Quantity::from("0.00040"))
        );
        let mut replay = query_recovery_fills();
        for fill in replay.as_array_mut().unwrap() {
            fill["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
        }

        state
            .stream_frames
            .send(json!({"channel": "user", "data": {"fills": replay}}))
            .unwrap();
        apply_query_stream_fills(&mut engine, &mut rx, 1).await;
        assert_query_recovery_cache(&cache.borrow(), coid, &[Money::from("0.008 USDC")], fees);
    }

    client.disconnect().await.unwrap();
}

async fn queue_query_recovery_acceptance(
    state: &TestServerState,
    client: &HyperliquidExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    engine: &mut ExecutionEngine,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> OrderAccepted {
    let init = query_recovery_submitted_order().events()[0].clone();
    let initialized = OrderAny::from_events(vec![init]).unwrap();
    let coid = initialized.client_order_id();
    cache
        .borrow_mut()
        .add_order(
            initialized.clone(),
            None,
            Some(*HYPERLIQUID_CLIENT_ID),
            true,
        )
        .unwrap();
    client.ws_dispatch_state().cleanup_terminal(&coid);
    *state.order_response_override.lock().await = Some(json!({
        "status": "ok", "response": {"type": "order", "data": {"statuses": [{"resting": {"oid": 900_029}}]}}
    }));
    client.submit_order(make_submit_cmd(&initialized)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    apply_query_events(engine, rx);

    let mut accepted = historical_order("BTC", 900_029);
    accepted["status"] = json!("open");
    accepted["order"]["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
    accepted["order"]["origSz"] = json!("0.001");
    accepted["order"]["sz"] = json!("0.001");
    accepted["order"]["limitPx"] = json!("92000");
    state
        .stream_frames
        .send(order_updates_frame(&[accepted]))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = event else {
        panic!("Expected streamed acceptance, received {event:?}");
    };

    accepted
}

struct ExecutionWarnings(Mutex<Vec<String>>);

impl log::Log for ExecutionWarnings {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Warn
            && metadata.target() == "nautilus_hyperliquid::execution"
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0.lock().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static EXECUTION_WARNINGS: ExecutionWarnings = ExecutionWarnings(Mutex::new(Vec::new()));

async fn capture_execution_warnings() -> tokio::sync::MutexGuard<'static, ()> {
    static INSTALL: Once = Once::new();
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    let guard = LOCK.lock().await;
    INSTALL.call_once(|| {
        log::set_logger(&EXECUTION_WARNINGS).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });

    EXECUTION_WARNINGS.0.lock().clear();
    guard
}

#[rstest]
#[case::complete_history(None, false)]
#[case::invalid_unrelated_timestamp(Some("time"), false)]
#[case::missing_unrelated_fee(Some("fee"), false)]
#[case::invalid_matching_timestamp(Some("time"), true)]
#[case::missing_matching_closed_pnl(Some("closedPnl"), true)]
#[case::invalid_matching_price(Some("px"), true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_defers_unrepresentable_commission(
    #[case] invalid_field: Option<&str>,
    #[case] invalid_matching_row: bool,
) {
    let _capture_guard = capture_execution_warnings().await;
    let state = query_recovery_state().await;
    let mut fills = query_recovery_fills();
    fills[1]["fee"] = json!("100000000000000");

    if let Some(field) = invalid_field {
        let invalid = if invalid_matching_row {
            &mut fills[1]
        } else {
            let unrelated = user_fill("ETH", 123);
            fills.as_array_mut().unwrap().insert(0, unrelated);
            &mut fills[0]
        };

        match field {
            "time" => invalid[field] = json!(u64::MAX),
            "px" => invalid[field] = json!("1000000000000000000"),
            _ => {
                invalid.as_object_mut().unwrap().remove(field).unwrap();
            }
        }
    }

    *state.user_fills_response.lock().await = Some(fills);
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let (mut client, mut rx, cache, mut engine) =
        query_recovery_client(state.clone(), order.clone()).await;
    let query = make_query_order_cmd(coid, order.venue_order_id());

    client.query_order(query.clone()).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    assert!(apply_query_events(&mut engine, &mut rx).is_empty());
    assert!(EXECUTION_WARNINGS.0.lock().iter().any(|message| {
        message.starts_with("query_order failed: failed to recover fills for O-QUERY-RECOVER")
            && message.contains("venue order 900029")
            && message.contains("Failed to create commission from fee")
    }));

    {
        let cache = cache.borrow();
        let current = cache.order(&coid).unwrap();
        assert_eq!(current.status(), OrderStatus::Accepted);
        assert_eq!(current.filled_qty(), Quantity::from("0.00000"));
        assert_eq!(current.events_ref(), order.events_ref());
        assert!(current.trade_ids().is_empty());
        assert!(current.commissions().is_empty());
        assert!(
            cache
                .positions_open(None, None, None, None, None)
                .is_empty()
        );
    }

    *state.user_fills_response.lock().await = Some(query_recovery_fills());

    let fees = [
        (Money::from("0.010 USDC"), Currency::USD()),
        (Money::from("-0.002 USDC"), Currency::USD()),
    ];

    for expected_reports in [2, 0] {
        client.query_order(query.clone()).unwrap();
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;

        let reports = apply_query_events(&mut engine, &mut rx);
        assert_eq!(reports.len(), expected_reports);
        assert_query_recovery_cache(&cache.borrow(), coid, &[Money::from("0.008 USDC")], fees);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::missing("missing")]
#[case::empty("empty")]
#[case::conflicting_fee("conflicting_fee")]
#[case::conflicting_liquidity("conflicting_liquidity")]
#[case::malformed_fee("malformed_fee")]
#[case::missing_fee("missing_fee")]
#[case::fee_currency("fee_currency")]
#[case::unresolved("unresolved")]
#[case::instrument("instrument")]
#[case::side("side")]
#[case::venue("venue")]
#[case::zero_qty("zero_qty")]
#[case::negative_qty("negative_qty")]
#[case::zero_price("zero_price")]
#[case::timestamp("timestamp")]
#[case::quantity_precision("quantity_precision")]
#[case::price_precision("price_precision")]
#[case::fee_precision("fee_precision")]
#[case::unrelated_fee_out_of_range("unrelated_fee_out_of_range")]
#[case::wrong_instrument_fee_out_of_range("wrong_instrument_fee_out_of_range")]
#[case::wrong_side_fee_out_of_range("wrong_side_fee_out_of_range")]
#[case::wrong_cloid_fee_out_of_range("wrong_cloid_fee_out_of_range")]
#[case::capped_missing("capped_missing")]
#[case::http_failure("http_failure")]
#[case::fill_cloid("fill_cloid")]
#[case::fill_cloid_duplicate("fill_cloid_duplicate")]
#[case::malformed_fill_cloid("malformed_fill_cloid")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_recovery_fallback_preserves_inference(#[case] failure: &str) {
    let state = query_recovery_state().await;
    let mut fills = query_recovery_fills();
    change_query_recovery_evidence(&mut fills, failure);
    *state.user_fills_response.lock().await = Some(fills);
    if failure == "http_failure" {
        state.fail_user_fills_count.store(1, Ordering::Relaxed);
    }

    let order = query_recovery_order();
    let coid = order.client_order_id();
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state, order).await;
    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900029")),
        ))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    assert!(apply_query_events(&mut engine, &mut rx).is_empty());
    {
        let cache = cache.borrow();
        let order = cache.order(&coid).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("0.00100"));
        assert_eq!(order.avg_px(), Some(dec!(92000)));
        assert_eq!(order.trade_ids().len(), 1);
        assert!(order.commissions().is_empty());
        let events = order.events();

        let fills: Vec<_> = events
            .iter()
            .filter_map(|event| {
                if let OrderEventAny::Filled(fill) = event {
                    Some(fill)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_qty, Quantity::from("0.00100"));
        assert_eq!(fills[0].last_px, Price::from("92000.00"));
        assert_eq!(fills[0].commission, None);
        let positions = cache.positions_open(None, Some(&order.instrument_id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.00100"));
        assert!(positions[0].commissions().is_empty());
    }

    client.disconnect().await.unwrap();
}

fn change_query_recovery_evidence(fills: &mut Value, failure: &str) {
    match failure {
        "missing" => {
            fills.as_array_mut().unwrap().pop();
        }
        "empty" => fills.as_array_mut().unwrap().clear(),
        "conflicting_fee" | "conflicting_liquidity" => {
            let mut replay = fills[0].clone();
            if failure == "conflicting_fee" {
                replay["fee"] = json!("0.02");
            } else {
                replay["crossed"] = json!(false);
            }

            fills.as_array_mut().unwrap().push(replay);
        }
        "malformed_fee" => fills[1]["fee"] = json!("invalid"),
        "missing_fee" => {
            fills[1].as_object_mut().unwrap().remove("fee");
        }
        "fee_currency" => fills[1]["feeToken"] = json!("UNKNOWN"),
        "unresolved" => fills[1]["coin"] = json!("UNKNOWN"),
        "instrument" => fills[1]["coin"] = json!("ETH"),
        "side" => fills[1]["side"] = json!("A"),
        "venue" => fills[1]["oid"] = json!(900_030),
        "zero_qty" => fills[1]["sz"] = json!("0"),
        "negative_qty" => fills[1]["sz"] = json!("-0.0006"),
        "zero_price" => fills[1]["px"] = json!("0"),
        "timestamp" => fills[1]["time"] = json!(u64::MAX),
        "quantity_precision" => fills[1]["sz"] = json!("0.0006001"),
        "price_precision" => fills[1]["px"] = json!("91000.123456789"),
        "fee_precision" => fills[1]["fee"] = json!("-0.002000001"),
        "unrelated_fee_out_of_range" => {
            let mut unrelated = user_fill("ETH", 123);
            unrelated["fee"] = json!("100000000000000");
            fills.as_array_mut().unwrap().push(unrelated);
        }
        "wrong_instrument_fee_out_of_range" => {
            fills[1]["coin"] = json!("ETH");
            fills[1]["fee"] = json!("100000000000000");
        }
        "wrong_side_fee_out_of_range" => {
            fills[1]["side"] = json!("A");
            fills[1]["fee"] = json!("100000000000000");
        }
        "wrong_cloid_fee_out_of_range" => {
            fills[1]["cloid"] =
                json!(Cloid::from_client_order_id(ClientOrderId::from("OTHER-ORDER")).to_hex());
            fills[1]["fee"] = json!("100000000000000");
        }
        "capped_missing" => {
            let rows = fills.as_array_mut().unwrap();
            rows.pop();
            rows.resize(2000, user_fill("ETH", 123));
        }
        "http_failure" => {}
        "fill_cloid" => {
            fills[1]["cloid"] =
                json!(Cloid::from_client_order_id(ClientOrderId::from("OTHER-ORDER")).to_hex());
        }
        "fill_cloid_duplicate" => {
            let mut replay = fills[0].clone();
            replay["cloid"] =
                json!(Cloid::from_client_order_id(ClientOrderId::from("OTHER-ORDER")).to_hex());
            fills.as_array_mut().unwrap().push(replay);
        }
        "malformed_fill_cloid" => fills[1]["cloid"] = json!("invalid"),
        _ => panic!("unknown failure {failure}"),
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_failed_status_leaves_stream_fills_processable() {
    let state = query_recovery_state().await;
    *state.order_status_response.lock().await = Some(json!({"status": "invalid"}));
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let fees = [
        (Money::from("0.010 USDC"), Currency::USD()),
        (Money::from("-0.002 USDC"), Currency::USD()),
    ];
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state.clone(), order).await;
    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900029")),
        ))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    assert!(rx.try_recv().is_err());
    assert_eq!(
        cache.borrow().order(&coid).unwrap().status(),
        OrderStatus::Accepted
    );
    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": query_recovery_fills()}}))
        .unwrap();
    apply_query_stream_fills(&mut engine, &mut rx, 2).await;
    assert_query_recovery_cache(&cache.borrow(), coid, &[Money::from("0.008 USDC")], fees);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::pending_modify("pending")]
#[case::replacement("replacement")]
#[case::changed_terms("terms")]
#[case::rebound("rebound")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_recovery_discards_changed_binding(#[case] transition: &str) {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let (mut client, mut rx, cache, mut engine) =
        query_recovery_client(state.clone(), order.clone()).await;
    state.pause_next_user_fills.store(true, Ordering::Release);
    client
        .query_order(make_query_order_cmd(coid, order.venue_order_id()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    let dispatch = client.ws_dispatch_state();
    if matches!(transition, "pending" | "replacement") {
        dispatch.mark_pending_modify(
            coid,
            VenueOrderId::from("900029"),
            Quantity::from("0.00200"),
            None,
        );
    }

    if transition == "rebound" {
        dispatch.record_venue_order_id(coid, VenueOrderId::from("900030"));
    }

    if transition == "replacement" {
        let update = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            coid,
            Quantity::from("0.00200"),
            UUID4::new(),
            UnixNanos::from(1_700_000_003_000_000_000_u64),
            UnixNanos::default(),
            false,
            Some(VenueOrderId::from("900030")),
            order.account_id(),
            Some(Price::from("93000.00")),
            None,
            None,
            false,
            None,
        );
        engine.process(&OrderEventAny::Updated(update));
        let current = cache.borrow().order(&coid).unwrap().clone();
        dispatch.register_context(OrderContext::from(&current));
        dispatch.record_venue_order_id(coid, VenueOrderId::from("900030"));
        dispatch.clear_pending_modify(&coid);
    }

    if transition == "terms" {
        let mut update = query_recovery_update(&order, "900029");
        update.price = Some(Price::from("93000.00"));
        engine.process(&OrderEventAny::Updated(update));
        dispatch.update_context_price(&coid, Some(Price::from("93000.00")));
    }

    state.info_release.notify_one();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let fills = apply_query_events(&mut engine, &mut rx);
    assert!(fills.is_empty());

    if transition == "replacement" {
        let cache = cache.borrow();
        let current = cache.order(&coid).unwrap();
        assert_eq!(current.venue_order_id(), Some(VenueOrderId::from("900030")));
        assert_eq!(current.status(), OrderStatus::Accepted);
        assert_eq!(current.quantity(), Quantity::from("0.00200"));
        assert_eq!(current.filled_qty(), Quantity::from("0.00000"));
        assert!(current.commissions().is_empty());
        assert!(
            cache
                .positions_open(None, None, None, None, None)
                .is_empty()
        );
    } else {
        assert_eq!(
            cache.borrow().order(&coid).unwrap().status(),
            OrderStatus::Filled
        );
        assert_eq!(dispatch.has_pending_modify(&coid), transition == "pending");

        if transition == "terms" {
            let cache = cache.borrow();
            let current = cache.order(&coid).unwrap();
            assert_eq!(current.venue_order_id(), Some(VenueOrderId::from("900029")));
            assert_eq!(current.avg_px(), Some(dec!(93000)));
            assert!(current.commissions().is_empty());
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_recovery_skips_fill_history_for_order_closed_during_query() {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let (mut client, mut rx, _cache, _engine) =
        query_recovery_client(state.clone(), order.clone()).await;
    state.pause_next_info.store(true, Ordering::Release);
    client
        .query_order(make_query_order_cmd(coid, order.venue_order_id()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    client.ws_dispatch_state().cleanup_terminal(&coid);
    state.info_release.notify_one();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0], ExecutionEvent::Report(ExecutionReport::Order(report))
        if report.venue_order_id == VenueOrderId::from("900029"))
    );
    assert!(
        state
            .info_requests
            .lock()
            .await
            .iter()
            .all(|r| r["type"] != "userFills")
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_without_oid_recovers_filled_order_by_cloid_in_engine() {
    let state = query_recovery_state().await;
    let order = query_recovery_submitted_order();
    let coid = order.client_order_id();
    let cloid = Cloid::from_client_order_id(coid).to_hex();
    state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["cloid"] =
        json!(cloid);
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state.clone(), order).await;
    let commissions = [Money::from("0.008 USDC")];

    let fees = [
        (Money::from("0.010 USDC"), Currency::USD()),
        (Money::from("-0.002 USDC"), Currency::USD()),
    ];

    for pass in 0..2 {
        client
            .query_order(make_query_order_cmd(coid, None))
            .unwrap();
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;
        let reports = apply_query_events(&mut engine, &mut rx);
        assert_eq!(reports.len(), if pass == 0 { 2 } else { 0 });
        assert_query_recovery_cache(&cache.borrow(), coid, &commissions, fees);
    }

    let mut replay = query_recovery_fills();
    for fill in replay.as_array_mut().unwrap() {
        fill["cloid"] = json!(cloid);
    }

    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": replay}}))
        .unwrap();
    apply_query_stream_fills(&mut engine, &mut rx, 2).await;
    assert_query_recovery_cache(&cache.borrow(), coid, &commissions, fees);
    let requests = state.info_requests.lock().await;
    let status_requests: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "orderStatus")
        .collect();
    assert_eq!(status_requests.len(), 2);
    assert_eq!(status_requests[0]["oid"], json!(cloid));
    assert_eq!(status_requests[1]["oid"], json!(900_029));
    assert_eq!(
        requests.iter().filter(|r| r["type"] == "userFills").count(),
        1
    );
    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_without_oid_stream_events_during_history_collection_book_once() {
    let state = query_recovery_state().await;
    let order = query_recovery_submitted_order();
    let coid = order.client_order_id();
    let cloid = Cloid::from_client_order_id(coid).to_hex();
    state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["cloid"] =
        json!(cloid);

    let fees = [
        (Money::from("0.010 USDC"), Currency::USDC()),
        (Money::from("-0.002 USDC"), Currency::USD()),
    ];

    let (mut client, mut rx, cache, mut engine) =
        query_recovery_client(state.clone(), order.clone()).await;

    // Submit through the client so the stream resolves the cloid; the venue reply carries no oid
    let init = order.events()[0].clone();
    let initialized = OrderAny::from_events(vec![init]).unwrap();
    cache
        .borrow_mut()
        .add_order(initialized.clone(), None, None, true)
        .unwrap();
    client.ws_dispatch_state().cleanup_terminal(&coid);
    *state.order_response_override.lock().await = Some(json!({
        "status": "ok", "response": {"type": "order", "data": {"statuses": ["waitingForFill"]}}
    }));
    client.submit_order(make_submit_cmd(&initialized)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    apply_query_events(&mut engine, &mut rx);
    assert_eq!(
        cache.borrow().order(&coid).unwrap().status(),
        OrderStatus::Submitted
    );
    assert_eq!(cache.borrow().order(&coid).unwrap().venue_order_id(), None);

    state.pause_next_user_fills.store(true, Ordering::Release);
    client
        .query_order(make_query_order_cmd(coid, None))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    let mut accepted = historical_order("BTC", 900_029);
    accepted["status"] = json!("open");
    accepted["order"]["cloid"] = json!(cloid);
    accepted["order"]["origSz"] = json!("0.001");
    accepted["order"]["sz"] = json!("0.001");
    accepted["order"]["limitPx"] = json!("92000");
    state
        .stream_frames
        .send(order_updates_frame(&[accepted]))
        .unwrap();
    let mut streamed = query_recovery_fills()[0].clone();
    streamed["cloid"] = json!(cloid);
    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [streamed]}}))
        .unwrap();
    apply_query_stream_fills(&mut engine, &mut rx, 1).await;
    assert_eq!(
        cache.borrow().order(&coid).unwrap().filled_qty(),
        Quantity::from("0.00040")
    );
    assert_eq!(
        client.ws_dispatch_state().cached_venue_order_id(&coid),
        Some(VenueOrderId::from("900029"))
    );

    state.info_release.notify_one();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let recovered = apply_query_events(&mut engine, &mut rx);
    assert_eq!(recovered.len(), 2);
    assert_query_recovery_cache(&cache.borrow(), coid, &[Money::from("0.008 USDC")], fees);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::canceled("canceled", Some(OrderStatus::Canceled))]
#[case::rejected("iocCancelRejected", Some(OrderStatus::Rejected))]
#[case::unknown("unknownOid", None)]
#[case::failed("invalid", None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_without_oid_queries_status_by_cloid(
    #[case] status: &str,
    #[case] expected: Option<OrderStatus>,
) {
    let coid = ClientOrderId::new("O-QUERY-006");
    let cloid = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(if expected.is_some() {
        let mut closed = historical_order("BTC", 900_006);
        closed["order"]["cloid"] = json!(cloid);
        closed["order"]["tif"] = json!("Ioc");
        closed["status"] = json!(status);
        json!({"status": "order", "order": closed})
    } else {
        json!({"status": status})
    });

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();

    client
        .query_order(make_query_order_cmd(coid, None))
        .unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let resolved: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => Some((
                report.venue_order_id,
                report.client_order_id,
                report.order_status,
            )),
            _ => None,
        })
        .collect();

    let expected: Vec<_> = expected
        .map(|status| (VenueOrderId::from("900006"), Some(coid), status))
        .into_iter()
        .collect();
    assert_eq!(resolved, expected);
    let requests = state.info_requests.lock().await;
    let status_requests: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "orderStatus")
        .collect();
    assert_eq!(status_requests.len(), 1);
    assert_eq!(status_requests[0]["oid"], json!(cloid));
    drop(requests);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::accepted(false)]
#[case::acceptance_queued(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generated_filled_report_defers_unrepresentable_commission(#[case] queued: bool) {
    let state = query_recovery_state().await;
    let mut fills = query_recovery_fills();
    fills[1]["fee"] = json!("100000000000000");
    *state.user_fills_response.lock().await = Some(fills);

    let order = if queued {
        query_recovery_submitted_order()
    } else {
        query_recovery_order()
    };

    let coid = order.client_order_id();
    let cmd = make_status_report_cmd(Some(coid), order.venue_order_id());
    let (mut client, mut rx, cache, mut engine) =
        query_recovery_client(state.clone(), order.clone()).await;

    let acceptance = if queued {
        let cloid = Cloid::from_client_order_id(coid).to_hex();
        state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["cloid"] =
            json!(cloid);
        let accepted =
            queue_query_recovery_acceptance(&state, &client, &cache, &mut engine, &mut rx).await;
        assert_eq!(accepted.venue_order_id, VenueOrderId::from("900029"));
        Some(accepted)
    } else {
        None
    };

    let order = cache.borrow().order(&coid).unwrap().clone();

    let error = run_report_task(client.generate_order_status_report_task(&cmd).unwrap())
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("matching venue fill commission cannot be represented as Money")
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(
        cache.borrow().order(&coid).unwrap().events_ref(),
        order.events_ref()
    );

    *state.user_fills_response.lock().await = Some(query_recovery_fills());
    let task = client.generate_order_status_report_task(&cmd).unwrap();
    task.collection.await;
    assert!(rx.try_recv().is_err());

    let error = (task.finish)().unwrap_err();
    assert!(error.to_string().contains("waiting for recovered fills"));

    if let Some(accepted) = acceptance {
        engine.process(&OrderEventAny::Accepted(accepted));
    }

    assert_eq!(apply_query_events(&mut engine, &mut rx).len(), 2);
    assert_query_recovery_cache(
        &cache.borrow(),
        coid,
        &[Money::from("0.008 USDC")],
        [
            (Money::from("0.010 USDC"), Currency::USD()),
            (Money::from("-0.002 USDC"), Currency::USD()),
        ],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::same_trade(true, false)]
#[case::different_trade(false, false)]
#[case::preexisting_trade(false, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generated_filled_report_checks_overlapping_fill(
    #[case] matching: bool,
    #[case] preexisting: bool,
) {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let cmd = make_status_report_cmd(Some(coid), order.venue_order_id());
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state, order).await;

    let finish = if preexisting {
        None
    } else {
        let task = client.generate_order_status_report_task(&cmd).unwrap();
        task.collection.await;
        Some(task.finish)
    };

    let mut fills = client
        .generate_fill_reports(GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            cmd.instrument_id,
            cmd.venue_order_id,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    fills.sort_by_key(|fill| fill.ts_event);
    let first = &mut fills[0];
    if !matching {
        first.trade_id = TradeId::from("T-INFERRED");
    }

    engine.reconcile_fill_report(first);
    let cached = cache.borrow().order(&coid).unwrap().clone();
    assert_eq!(cached.filled_qty(), Quantity::from("0.00040"));

    let result = match finish {
        Some(finish) => finish(),
        None => client.generate_order_status_report(&cmd).await,
    };

    let handled = apply_query_events(&mut engine, &mut rx);

    if matching {
        let error = result.unwrap_err();
        assert!(error.to_string().contains("waiting for recovered fills"));
        assert_eq!(handled.len(), 1);
        assert_query_recovery_cache(
            &cache.borrow(),
            coid,
            &[Money::from("0.008 USDC")],
            [
                (Money::from("0.010 USDC"), Currency::USD()),
                (Money::from("-0.002 USDC"), Currency::USD()),
            ],
        );
    } else if preexisting {
        let report = result.unwrap().unwrap();
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert!(handled.is_empty());
        engine.reconcile_order_status_report(&report);
        let closed = cache.borrow().order(&coid).unwrap().clone();
        assert_eq!(closed.status(), OrderStatus::Filled);
        assert_eq!(closed.filled_qty(), Quantity::from("0.00100"));
    } else {
        let error = result.unwrap_err();
        assert!(error.to_string().contains("cached fills differ"));
        assert!(handled.is_empty());
        assert_eq!(
            cache.borrow().order(&coid).unwrap().events_ref(),
            cached.events_ref()
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::full_history_with_fills(false, true, "accepted")]
#[case::full_history_without_fills(false, false, "accepted")]
#[case::open_only_with_fills(true, true, "accepted")]
#[case::open_only_without_fills(true, false, "accepted")]
#[case::missed_acceptance(false, true, "submitted")]
#[case::rest_acceptance(false, true, "rest_acceptance")]
#[case::pending_cancel(false, true, "pending_cancel")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_periodic_order_reconciliation_handles_deferred_fill_evidence(
    #[case] open_only: bool,
    #[case] history_available: bool,
    #[case] scenario: &str,
) {
    let state = query_recovery_state().await;
    let mut fills = query_recovery_fills();
    if history_available {
        fills[1]["fee"] = json!("100000000000000");
    } else {
        change_query_recovery_evidence(&mut fills, "empty");
    }

    *state.user_fills_response.lock().await = Some(fills);

    let order = if scenario == "accepted" {
        query_recovery_order()
    } else {
        query_recovery_submitted_order()
    };

    let coid = order.client_order_id();
    if scenario != "accepted" {
        let cloid = Cloid::from_client_order_id(coid).to_hex();
        state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["cloid"] =
            json!(cloid);
    }

    let (mut client, mut rx, cache, mut engine) =
        query_recovery_client(state.clone(), order.clone()).await;
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*HYPERLIQUID_CLIENT_ID), true)
        .unwrap();

    let mut manager = query_recovery_manager(cache.clone(), open_only);

    if scenario == "rest_acceptance" {
        let filled = state.order_status_response.lock().await.clone().unwrap();
        let mut open = filled.clone();
        open["order"]["status"] = json!("open");
        open["order"]["order"]["sz"] = open["order"]["order"]["origSz"].clone();
        *state.order_status_response.lock().await = Some(open);

        let events = manager.check_open_orders(&[&client]).await;

        let [OrderEventAny::Accepted(accepted)] = events.as_slice() else {
            panic!("Expected a REST acceptance, received {events:?}");
        };

        assert_eq!(accepted.venue_order_id, VenueOrderId::from("900029"));
        engine.process(&events[0]);
        *state.order_status_response.lock().await = Some(filled);
    }

    let before = cache.borrow().order(&coid).unwrap().clone();
    let initial = manager.check_open_orders(&[&client]).await;

    if history_available {
        assert!(initial.is_empty());
        assert!(rx.try_recv().is_err());
        assert_eq!(
            cache.borrow().order(&coid).unwrap().events_ref(),
            before.events_ref()
        );

        *state.user_fills_response.lock().await = Some(query_recovery_fills());
        assert!(manager.check_open_orders(&[&client]).await.is_empty());

        let Ok(ExecutionEvent::Report(ExecutionReport::Fill(first))) = rx.try_recv() else {
            panic!("Expected the first recovered fill");
        };

        engine.reconcile_fill_report(&first);
        assert_eq!(
            cache.borrow().order(&coid).unwrap().filled_qty(),
            Quantity::from("0.00040")
        );

        if scenario == "pending_cancel" {
            engine.process(&OrderEventAny::PendingCancel(OrderPendingCancel::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                coid,
                order.account_id(),
                UUID4::new(),
                first.ts_event,
                first.ts_init,
                false,
                Some(first.venue_order_id),
                None,
            )));
            assert_eq!(
                cache.borrow().order(&coid).unwrap().status(),
                OrderStatus::PendingCancel
            );
        }

        assert!(manager.check_open_orders(&[&client]).await.is_empty());
        let remaining = apply_query_events(&mut engine, &mut rx);
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].trade_id, remaining[1].trade_id);
        assert!(manager.check_open_orders(&[&client]).await.is_empty());

        engine.reconcile_fill_report(&first);
        for fill in &remaining {
            engine.reconcile_fill_report(fill);
        }

        assert_query_recovery_cache(
            &cache.borrow(),
            coid,
            &[Money::from("0.008 USDC")],
            [
                (Money::from("0.010 USDC"), Currency::USD()),
                (Money::from("-0.002 USDC"), Currency::USD()),
            ],
        );
    } else {
        assert!(initial.is_empty());
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_periodic_order_reconciliation_defers_queued_terminal_fills() {
    let state = query_recovery_state().await;
    let order = query_recovery_submitted_order();
    let coid = order.client_order_id();
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state.clone(), order).await;
    let accepted =
        queue_query_recovery_acceptance(&state, &client, &cache, &mut engine, &mut rx).await;
    engine.process(&OrderEventAny::Accepted(accepted));
    let order = cache.borrow().order(&coid).unwrap().clone();
    assert_eq!(order.status(), OrderStatus::Accepted);

    let mut manager = query_recovery_manager(cache.clone(), false);
    let clients: [&dyn ExecutionClient; 1] = [&client];
    state.pause_next_order_status.store(true, Ordering::Release);
    let queue_fills = async {
        tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
            .await
            .unwrap();
        let cloid = Cloid::from_client_order_id(coid).to_hex();
        let mut fills = query_recovery_fills();
        for fill in fills.as_array_mut().unwrap() {
            fill["cloid"] = json!(cloid);
        }

        state
            .stream_frames
            .send(json!({"channel": "user", "data": {"fills": fills}}))
            .unwrap();
        wait_until_async(
            || async { client.ws_dispatch_state().lookup_context(&coid).is_none() },
            Duration::from_secs(5),
        )
        .await;
        state.info_release.notify_one();
    };

    let (events, ()) = tokio::join!(manager.check_open_orders(&clients), queue_fills);
    assert!(
        events.is_empty(),
        "Unexpected reconciliation events: {events:?}"
    );
    assert_eq!(
        cache.borrow().order(&coid).unwrap().events_ref(),
        order.events_ref()
    );
    apply_query_stream_fills(&mut engine, &mut rx, 2).await;
    assert_query_recovery_cache(
        &cache.borrow(),
        coid,
        &[Money::from("0.008 USDC")],
        [
            (Money::from("0.010 USDC"), Currency::USDC()),
            (Money::from("-0.002 USDC"), Currency::USDC()),
        ],
    );
    client.disconnect().await.unwrap();
}

fn query_recovery_manager(cache: Rc<RefCell<Cache>>, open_only: bool) -> ExecutionManager {
    ExecutionManager::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache,
        ExecutionManagerConfig {
            open_check_open_only: open_only,
            open_check_lookback_mins: None,
            open_check_threshold_ns: DurationNanos::ZERO,
            open_check_missing_retries: 1,
            single_order_query_delay_ms: 0,
            ..Default::default()
        },
    )
    .unwrap()
}

#[rstest]
#[case::quote("quote")]
#[case::reduce_only("reduce_only")]
#[case::contingent("contingent")]
#[case::market("market")]
#[case::modified("modified")]
#[case::pending_modify("pending_modify")]
#[case::untracked("untracked")]
#[case::wrong_bound("wrong_bound")]
#[case::previous_fill("previous_fill")]
#[case::partial_status("partial_status")]
#[case::wrong_report_cloid("wrong_report_cloid")]
#[case::wrong_account("wrong_account")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_excluded_orders_keep_existing_path(#[case] exclusion: &str) {
    let state = query_recovery_state().await;
    let mut order = query_recovery_order();
    let coid = order.client_order_id();
    if matches!(exclusion, "quote" | "reduce_only" | "contingent" | "market") {
        let mut events: Vec<_> = order.events().into_iter().cloned().collect();

        let OrderEventAny::Initialized(init) = &mut events[0] else {
            unreachable!()
        };

        match exclusion {
            "quote" => init.quote_quantity = true,
            "reduce_only" => init.reduce_only = true,
            "contingent" => {
                init.contingency_type = Some(ContingencyType::Oto);
                init.linked_order_ids = Some(vec![ClientOrderId::from("O-QUERY-CHILD")]);
                init.order_list_id = Some(OrderListId::from("OL-QUERY"));
            }
            "market" => {
                init.order_type = OrderType::Market;
                init.price = None;
            }
            _ => unreachable!(),
        }

        order = OrderAny::from_events(events).unwrap();
    }

    if exclusion == "modified" {
        order
            .apply(OrderEventAny::Updated(query_recovery_update(
                &order, "900029",
            )))
            .unwrap();
    }

    if exclusion == "partial_status" {
        state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["sz"] =
            json!("0.0006");
    }

    if exclusion == "wrong_report_cloid" {
        state.order_status_response.lock().await.as_mut().unwrap()["order"]["order"]["cloid"] =
            json!(Cloid::from_client_order_id(ClientOrderId::from("OTHER-ORDER")).to_hex());
    }

    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state.clone(), order).await;
    let dispatch = client.ws_dispatch_state();

    match exclusion {
        "pending_modify" => {
            dispatch.mark_pending_modify(
                coid,
                VenueOrderId::from("900029"),
                Quantity::from("0.00200"),
                None,
            );
        }
        "untracked" => dispatch.cleanup_terminal(&coid),
        "wrong_bound" => dispatch.record_venue_order_id(coid, VenueOrderId::from("900030")),
        "previous_fill" => {
            state
                .stream_frames
                .send(json!({"channel": "user", "data": {"fills": [query_recovery_fills()[0]]}}))
                .unwrap();
            apply_query_stream_fills(&mut engine, &mut rx, 1).await;
        }
        "wrong_account" => {
            let mut events: Vec<_> = cache
                .borrow()
                .order(&coid)
                .unwrap()
                .events()
                .into_iter()
                .cloned()
                .collect();

            let OrderEventAny::Accepted(accepted) = &mut events[2] else {
                unreachable!()
            };

            accepted.account_id = AccountId::from("HYPERLIQUID-OTHER");
            let order = OrderAny::from_events(events).unwrap();
            cache
                .borrow_mut()
                .add_order(order, None, None, true)
                .unwrap();
        }
        _ => {}
    }

    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900029")),
        ))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0], ExecutionEvent::Report(ExecutionReport::Order(report))
        if report.venue_order_id == VenueOrderId::from("900029"))
    );
    assert!(
        state
            .info_requests
            .lock()
            .await
            .iter()
            .all(|r| r["type"] != "userFills")
    );
    client.disconnect().await.unwrap();
}

fn query_recovery_update(order: &OrderAny, oid: &str) -> OrderUpdated {
    OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.quantity(),
        UUID4::new(),
        UnixNanos::from(1_700_000_003_000_000_000_u64),
        UnixNanos::default(),
        false,
        Some(VenueOrderId::from(oid)),
        order.account_id(),
        order.price(),
        None,
        None,
        false,
        None,
    )
}

#[rstest]
fn test_query_order_rest_and_ws_fill_identity_agree() {
    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_perp_instrument_to_cache(&cache);
    let cache = cache.borrow();
    let instrument = cache
        .instrument(&InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .unwrap();

    for raw in query_recovery_fills().as_array().unwrap() {
        let rest = serde_json::from_value(raw.clone()).unwrap();
        let stream = serde_json::from_value(raw.clone()).unwrap();
        let rest = nautilus_hyperliquid::http::parse::parse_fill_report(
            &rest,
            instrument,
            AccountId::from("HYPERLIQUID-001"),
            UnixNanos::from(123),
        )
        .unwrap();
        let mut stream = nautilus_hyperliquid::websocket::parse::parse_ws_fill_report(
            &stream,
            instrument,
            AccountId::from("HYPERLIQUID-001"),
            UnixNanos::from(123),
        )
        .unwrap();
        stream.report_id = rest.report_id;
        assert_eq!(stream, rest);
    }
}

async fn external_order_engine(
    remaining_sz: &str,
) -> (
    ExecutionEngine,
    Rc<RefCell<Cache>>,
    OrderStatusReport,
    Vec<FillReport>,
) {
    let state = query_recovery_state().await;
    let mut status = state.order_status_response.lock().await.clone().unwrap();
    status["order"]["order"]["sz"] = json!(remaining_sz);
    let (client, _rx, cache) = create_test_execution_client(start_mock_server(state).await);
    let account_id = AccountId::from("HYPERLIQUID-001");
    add_test_account_to_cache(&cache, account_id);
    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();

    let report = nautilus_hyperliquid::websocket::parse::parse_ws_order_status_report(
        &serde_json::from_value(status["order"].clone()).unwrap(),
        &instrument,
        account_id,
        UnixNanos::default(),
    )
    .unwrap();
    let fills = serde_json::from_value::<Vec<WsFillData>>(query_recovery_fills())
        .unwrap()
        .iter()
        .map(|fill| {
            parse_ws_fill_report(fill, &instrument, account_id, UnixNanos::default()).unwrap()
        })
        .collect();

    (engine, cache, report, fills)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_external_filled_status_waits_for_ws_fills() {
    let (mut engine, cache, report, fills) = external_order_engine("0").await;

    engine.reconcile_order_status_report(&report);

    for fill in &fills {
        engine.reconcile_fill_report(fill);
    }

    assert_query_recovery_cache(
        &cache.borrow(),
        ClientOrderId::from("900029"),
        &[Money::from("0.008 USDC")],
        [
            (Money::from("0.010 USDC"), Currency::USD()),
            (Money::from("-0.002 USDC"), Currency::USD()),
        ],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_external_partial_ioc_closes_on_repeated_cancel() {
    let (mut engine, cache, report, fills) = external_order_engine("0.0006").await;
    let coid = ClientOrderId::from("900029");
    let status = || cache.borrow().order(&coid).unwrap().status();

    // The venue labels this order `filled`, with the canceled remainder in `sz`
    assert_eq!(report.order_status, OrderStatus::Canceled);
    engine.reconcile_order_status_report(&report);
    assert_eq!(status(), OrderStatus::Accepted);

    engine.reconcile_fill_report(&fills[0]);
    assert_eq!(status(), OrderStatus::PartiallyFilled);

    engine.reconcile_order_status_report(&report);
    assert_eq!(status(), OrderStatus::Canceled);

    let cache = cache.borrow();
    let order = cache.order(&coid).unwrap();
    assert_eq!(order.quantity(), Quantity::from("0.00100"));
    assert_eq!(order.filled_qty(), Quantity::from("0.00040"));
    assert_eq!(order.avg_px(), Some(dec!(90000)));
    assert_eq!(order.trade_ids(), vec![&fills[0].trade_id]);
    assert_eq!(
        order.commissions().get(&Currency::USDC()),
        Some(&Money::from("0.010 USDC"))
    );
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from("0.00040"));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_emits_report_from_cloid_open_match() {
    // cloid-open-query hits: the cached oid is authoritative and the handler
    // must forward the live report to the engine via send_order_status_report.
    let coid = ClientOrderId::new("O-QUERY-001");
    let cloid_hex = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([{
        "coin": "BTC",
        "side": "B",
        "limitPx": "95000.0",
        "sz": "0.001",
        "oid": 900_001,
        "timestamp": 1_700_000_000_000_u64,
        "origSz": "0.001",
        "cloid": cloid_hex,
    }]));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900001")),
        ))
        .unwrap();

    let reports = drain_order_status_reports(&client, &mut rx).await;
    assert_eq!(
        reports.len(),
        1,
        "cloid-open match should emit exactly one report"
    );
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("900001"));
    assert_eq!(reports[0].order_status, OrderStatus::Accepted);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::matching(Some(true), true, OrderStatus::Canceled, 1)]
#[case::missing(None, true, OrderStatus::Canceled, 1)]
#[case::conflicting(Some(false), true, OrderStatus::PendingCancel, 0)]
#[case::superseded(Some(true), false, OrderStatus::PendingCancel, 0)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_falls_back_to_oid_when_cloid_misses(
    #[case] cloid_matches: Option<bool>,
    #[case] current_leg: bool,
    #[case] expected_status: OrderStatus,
    #[case] expected_cancels: usize,
) {
    let order = query_pending_cancel_order();
    let coid = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    assert_eq!(order.status(), OrderStatus::PendingCancel);

    let cloid = cloid_matches.map(|matches| {
        let id = if matches {
            coid
        } else {
            ClientOrderId::new("O-QUERY-DIFFERENT")
        };

        Cloid::from_client_order_id(id).to_hex()
    });

    let expected_id = if !current_leg || cloid_matches == Some(false) {
        ClientOrderId::new(cloid.as_deref().unwrap())
    } else {
        coid
    };

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "92000.0",
                "sz": "0.001",
                "oid": 900_029,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.001",
                "cloid": cloid,
                "reduceOnly": false,
            },
            "status": "canceled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let account_id = order.account_id().unwrap();
    let instrument_id = order.instrument_id();
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state.clone(), order).await;
    if !current_leg {
        client
            .ws_dispatch_state()
            .record_venue_order_id(coid, VenueOrderId::from("900030"));
    }

    state.info_requests.lock().await.clear();

    for _ in 0..2 {
        client
            .query_order(make_query_order_cmd(coid, Some(venue_order_id)))
            .unwrap();
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;

        let Ok(ExecutionEvent::Report(ExecutionReport::Order(report))) = rx.try_recv() else {
            panic!("expected exactly one order status report");
        };

        assert!(rx.try_recv().is_err());
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.client_order_id, Some(expected_id));
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, Quantity::from("0.00000"));
        assert!(!report.reduce_only);
        engine.reconcile_order_status_report(&report);
    }

    let queries: Vec<_> = state
        .info_requests
        .lock()
        .await
        .iter()
        .filter(|row| row["type"] == "orderStatus")
        .map(|row| row["oid"].clone())
        .collect();
    assert_eq!(queries, vec![json!(900_029), json!(900_029)]);

    {
        let cache = cache.borrow();
        let order = cache.order(&coid).unwrap();
        assert_eq!(order.status(), expected_status);
        assert_eq!(
            order
                .events_ref()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            expected_cancels,
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_order_retains_cancel_retry_until_partial_fill_arrives() {
    let order = query_pending_cancel_order();
    let coid = order.client_order_id();
    let cloid = Cloid::from_client_order_id(coid).to_hex();
    let venue_order_id = order.venue_order_id().unwrap();
    let fill = query_cancel_fill(&order);
    let filled_qty = fill.last_qty;
    let trade_id = fill.trade_id;

    let state = query_recovery_state().await;

    {
        let mut response = state.order_status_response.lock().await;
        let status = &mut response.as_mut().unwrap()["order"];
        status["status"] = json!("canceled");
        status["order"]["sz"] = json!("0.00060");
        status["order"]["cloid"] = json!(cloid);
    }

    let (client, mut rx, cache, mut engine) = query_recovery_client(state, order).await;
    engine.register_default_client(Box::new(client));

    let mut manager = ExecutionManager::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        ExecutionManagerConfig {
            inflight_threshold_ms: 100,
            ..Default::default()
        },
    )
    .unwrap();

    tokio::time::pause();
    manager.register_inflight(coid, UUID4::new());

    for (expected_id, expected_retries) in [(ClientOrderId::from(cloid.as_str()), 1), (coid, 0)] {
        tokio::time::advance(Duration::from_millis(101)).await;
        let mut check = manager.check_inflight_orders();
        assert!(check.events.is_empty());
        assert_eq!(check.queries.len(), 1);
        tokio::time::resume();

        engine.execute(check.queries.pop().unwrap());

        let Some(ExecutionEvent::Report(report)) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected a query order status report");
        };

        manager.observe_execution_report(&report);
        engine.reconcile_execution_report(&report);

        let ExecutionReport::Order(report) = report else {
            panic!("expected an order status report");
        };

        assert_eq!(manager.recon_check_retry_count(&coid), expected_retries);
        assert_eq!(report.client_order_id, Some(expected_id));
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.filled_qty, filled_qty);
        assert_eq!(report.order_status, OrderStatus::Canceled);

        if expected_retries == 1 {
            assert_eq!(
                cache.borrow().order(&coid).unwrap().status(),
                OrderStatus::PendingCancel
            );
            let fill = ExecutionReport::Fill(Box::new(fill.clone()));
            manager.observe_execution_report(&fill);
            engine.reconcile_execution_report(&fill);
            tokio::time::pause();
        }
    }

    let order = cache.borrow().order_owned(&coid).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.filled_qty(), filled_qty);
    assert_eq!(order.trade_ids(), vec![&trade_id]);
    assert_eq!(
        order
            .events_ref()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
            .count(),
        1,
    );

    engine.disconnect().await.unwrap();
}

#[rstest]
#[case::binding_recorded(false, "0.00040", 2)]
#[case::fill_before_binding(true, "0.00050", 1)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_order_keeps_raw_cloid_for_replacement_with_prior_fills(
    #[case] fill_before_binding: bool,
    #[case] cached_filled_qty: &str,
    #[case] known_venue_ids: usize,
) {
    let order = query_recovery_order();
    let coid = order.client_order_id();
    let cloid = Cloid::from_client_order_id(coid).to_hex();
    let replacement_id = VenueOrderId::from("900030");
    let fill = query_cancel_fill(&order);

    let state = query_recovery_state().await;

    {
        let mut response = state.order_status_response.lock().await;
        let status = &mut response.as_mut().unwrap()["order"];
        status["status"] = json!("canceled");
        status["statusTimestamp"] = json!(1_700_000_004_000_u64);
        status["order"]["oid"] = json!(900_030);
        status["order"]["origSz"] = json!("0.00060");
        status["order"]["sz"] = json!("0.00040");
        status["order"]["cloid"] = json!(cloid);
    }

    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state, order.clone()).await;
    engine.reconcile_fill_report(&fill);

    if fill_before_binding {
        let replacement_fill = OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(coid)
            .venue_order_id(replacement_id)
            .account_id(fill.account_id)
            .trade_id(TradeId::from("T-REPLACEMENT-BEFORE-BINDING"))
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_qty(Quantity::from("0.00010"))
            .last_px(fill.last_px)
            .currency(fill.commission.currency)
            .commission(fill.commission)
            .ts_event(UnixNanos::from(1_700_000_002_000_000_000))
            .build();
        engine.process(&OrderEventAny::Filled(replacement_fill));
    }

    engine.process(&OrderEventAny::Updated(query_recovery_update(
        &order,
        replacement_id.as_str(),
    )));
    client
        .ws_dispatch_state()
        .record_venue_order_id(coid, replacement_id);

    let before = cache.borrow().order_owned(&coid).unwrap();
    assert_eq!(before.venue_order_id(), Some(replacement_id));
    assert_eq!(before.status(), OrderStatus::PartiallyFilled);
    assert_eq!(before.filled_qty(), Quantity::from(cached_filled_qty));
    assert_eq!(before.venue_order_ids().len(), known_venue_ids);

    client
        .query_order(make_query_order_cmd(coid, Some(replacement_id)))
        .unwrap();

    let Some(ExecutionEvent::Report(ExecutionReport::Order(report))) =
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected the current venue order's status report");
    };

    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from(cloid.as_str()))
    );
    assert_eq!(report.venue_order_id, replacement_id);
    assert_eq!(report.filled_qty, Quantity::from("0.00020"));
    assert_eq!(report.order_status, OrderStatus::Canceled);
    engine.reconcile_order_status_report(&report);
    assert_eq!(
        cache.borrow().order(&coid).unwrap().events_ref(),
        before.events_ref()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_suppresses_old_leg_cancel_during_modify() {
    // Mid cancel-replace the order is PendingUpdate on the OLD oid and the new
    // leg is not yet in frontendOpenOrders, so the cloid-open probe misses and
    // the oid fallback returns the old leg's Canceled. With a modify in flight
    // that stale cancel must be dropped (it would wrongly terminate the live
    // order now that the Guard 1 removal in reconcile_order_report no longer
    // defers it) and the order left pending.
    let old_voi = VenueOrderId::from("900002");

    let state = TestServerState::default();
    // New leg absent: the cloid-open probe misses.
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    // Old leg reports Canceled: the oid fallback would forward this if it ran.
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 900_002,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.001",
            },
            "status": "canceled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-QUERY-MODIFY-INFLIGHT");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let coid = order.client_order_id();

    // Establish an unconfirmed modify through the production path. The success
    // response leaves the pending marker set (cleared only on ACCEPTED(new) or
    // failure), so the cached venue_order_id still points at the old leg.
    let modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        coid,
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.modify_order(modify).unwrap();

    let dispatch = client.ws_dispatch_state().clone();
    wait_until_async(
        move || {
            let dispatch = dispatch.clone();
            async move { dispatch.pending_modify(&coid).is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .query_order(make_query_order_cmd(coid, Some(old_voi)))
        .unwrap();

    let reports = drain_order_status_reports(&client, &mut rx).await;
    assert!(
        !reports.iter().any(|report| report.venue_order_id == old_voi
            && report.order_status == OrderStatus::Canceled),
        "a pending modify must suppress the stale old-leg Canceled on the query path",
    );
    assert!(
        reports.is_empty(),
        "in-flight modify with an absent new leg must emit nothing, was {reports:?}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_forwards_old_leg_fill_during_modify() {
    // The query path is the backstop that recovers a dropped WS event. If the
    // old leg fills mid cancel-replace before the replacement appears, the oid
    // fallback is the only source of that Filled report, so the in-flight-modify
    // suppression must drop only the stale Canceled, never a fill.
    let old_voi = VenueOrderId::from("900002");

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 900_002,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.001",
            },
            "status": "filled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order("O-QUERY-MODIFY-FILL");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let coid = order.client_order_id();

    let modify = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        coid,
        Some(old_voi),
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.modify_order(modify).unwrap();

    let dispatch = client.ws_dispatch_state().clone();
    wait_until_async(
        move || {
            let dispatch = dispatch.clone();
            async move { dispatch.pending_modify(&coid).is_some() }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .query_order(make_query_order_cmd(coid, Some(old_voi)))
        .unwrap();

    let reports = drain_order_status_reports(&client, &mut rx).await;
    assert_eq!(
        reports.len(),
        1,
        "a fill on the old leg during a modify must be forwarded for reconciliation",
    );
    assert_eq!(reports[0].venue_order_id, old_voi);
    assert_eq!(reports[0].order_status, OrderStatus::Filled);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_oid_fallback_runs_when_cloid_request_errors() {
    // Sustained frontendOpenOrders outage: both the cloid-open probe and the
    // frontendOpenOrders call inside request_order_status_report must fail,
    // so the handler and HTTP request path must both tolerate the outage and still
    // resolve the order via info_order_status.
    let coid = ClientOrderId::new("O-QUERY-003");

    let state = TestServerState::default();
    // Fail enough times to cover both frontendOpenOrders requests made during
    // this query (cloid lookup + oid fallback's own prefetch).
    state
        .fail_frontend_open_orders_count
        .store(4, Ordering::Relaxed);
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC",
                "side": "B",
                "limitPx": "95000.0",
                "sz": "0.0",
                "oid": 900_003,
                "timestamp": 1_700_000_000_000_u64,
                "origSz": "0.001",
            },
            "status": "filled",
            "statusTimestamp": 1_700_001_000_000_u64,
        }
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900003")),
        ))
        .unwrap();

    let reports = drain_order_status_reports(&client, &mut rx).await;
    assert_eq!(
        reports.len(),
        1,
        "cloid transport error must not abort the oid fallback",
    );
    assert_eq!(reports[0].order_status, OrderStatus::Filled);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_cloid_only_without_cached_voi() {
    // Command carries no venue_order_id and the cache has no mapping either.
    // The handler must still run the cloid-open probe and forward any hit.
    let coid = ClientOrderId::new("O-QUERY-004");
    let cloid_hex = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([{
        "coin": "BTC",
        "side": "B",
        "limitPx": "95000.0",
        "sz": "0.001",
        "oid": 900_004,
        "timestamp": 1_700_000_000_000_u64,
        "origSz": "0.001",
        "cloid": cloid_hex,
    }]));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .query_order(make_query_order_cmd(coid, None))
        .unwrap();

    let reports = drain_order_status_reports(&client, &mut rx).await;
    assert_eq!(
        reports.len(),
        1,
        "cloid-only query must still resolve via frontendOpenOrders",
    );
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("900004"));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_unknown_returns_silently() {
    // Order is gone from both open set and orderStatus; the handler must
    // log and emit nothing.
    let coid = ClientOrderId::new("O-QUERY-005");

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await = Some(json!({"status": "unknownOid"}));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .query_order(make_query_order_cmd(
            coid,
            Some(VenueOrderId::from("900005")),
        ))
        .unwrap();

    let reports = drain_order_status_reports(&client, &mut rx).await;
    assert!(
        reports.is_empty(),
        "unknownOid must not emit an order status report",
    );

    client.disconnect().await.unwrap();
}

async fn drain_denied_events(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<(ClientOrderId, String)> {
    drain_settled_events(client, rx)
        .await
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                Some((denied.client_order_id, denied.reason.to_string()))
            }
            _ => None,
        })
        .collect()
}

async fn drain_rejected_events(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<(ClientOrderId, String)> {
    drain_settled_events(client, rx)
        .await
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) => {
                Some((rejected.client_order_id, rejected.reason.to_string()))
            }
            _ => None,
        })
        .collect()
}

fn make_limit_order_on_instrument(id: &str, instrument_id: InstrumentId) -> OrderAny {
    OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        ClientOrderId::from(id),
        OrderSide::Buy,
        Quantity::from("0.0001"),
        Price::from("56730.0"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ))
}

fn make_market_order(id: &str) -> OrderAny {
    OrderAny::Market(MarketOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        ClientOrderId::from(id),
        OrderSide::Buy,
        Quantity::from("0.0001"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ))
}

fn make_order_with_time_in_force(
    order_type: OrderType,
    side: OrderSide,
    time_in_force: TimeInForce,
    post_only: bool,
) -> OrderAny {
    let price = match order_type {
        OrderType::LimitIfTouched => "57500.0", // A buy needs its trigger at or below its price
        _ => "56730.0",
    };

    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .client_order_id(ClientOrderId::from(format!(
            "O-{order_type}-{time_in_force}-{post_only}"
        )))
        .side(side)
        .quantity(Quantity::from("0.0001"))
        .price(Price::from(price))
        .trigger_price(Price::from("57000.0"))
        .trigger_type(TriggerType::LastPrice)
        .time_in_force(time_in_force)
        .post_only(post_only);

    if time_in_force == TimeInForce::Gtd {
        builder.expire_time(UnixNanos::from(4_102_444_800_000_000_000));
    }

    builder.build()
}

fn make_orders_with_unsupported_time_in_force() -> Vec<OrderAny> {
    use TimeInForce::{AtTheClose, AtTheOpen, Day, Fok, Gtd, Ioc};

    let cases: [(OrderType, bool, &[TimeInForce]); 7] = [
        // The model rejects a GTD market order
        (OrderType::Market, false, &[Fok, Day, AtTheOpen, AtTheClose]),
        (
            OrderType::Limit,
            false,
            &[Fok, Gtd, Day, AtTheOpen, AtTheClose],
        ),
        (
            OrderType::Limit,
            true,
            &[Ioc, Fok, Gtd, Day, AtTheOpen, AtTheClose],
        ),
        (
            OrderType::StopMarket,
            false,
            &[Fok, Gtd, Day, AtTheOpen, AtTheClose],
        ),
        (
            OrderType::MarketIfTouched,
            false,
            &[Fok, Gtd, Day, AtTheOpen, AtTheClose],
        ),
        (
            OrderType::StopLimit,
            false,
            &[Ioc, Fok, Gtd, Day, AtTheOpen, AtTheClose],
        ),
        (
            OrderType::LimitIfTouched,
            false,
            &[Ioc, Fok, Gtd, Day, AtTheOpen, AtTheClose],
        ),
    ];

    cases
        .iter()
        .flat_map(|(order_type, post_only, values)| {
            values.iter().map(|time_in_force| {
                make_order_with_time_in_force(
                    *order_type,
                    OrderSide::Buy,
                    *time_in_force,
                    *post_only,
                )
            })
        })
        .collect()
}

fn unsupported_time_in_force_reason(order: &OrderAny) -> String {
    format!("UNSUPPORTED_TIME_IN_FORCE: {}", order.time_in_force())
}

const UNSUPPORTED_DISPLAY_QTY_REASON: &str =
    "VALIDATION_FAILED: Hyperliquid does not support display_qty iceberg instructions";

fn orders_with_unsupported_instructions(
    linked_order_id: Option<ClientOrderId>,
) -> Vec<(OrderAny, &'static str)> {
    [
        (
            OrderType::Limit,
            "O-DISPLAY-QTY",
            Some("0.0001"),
            UNSUPPORTED_DISPLAY_QTY_REASON,
        ),
        (
            OrderType::Limit,
            "O-ZERO-DISPLAY-QTY",
            Some("0.0000"),
            UNSUPPORTED_DISPLAY_QTY_REASON,
        ),
        (
            OrderType::Limit,
            "O-FULL-DISPLAY-QTY",
            Some("0.0002"),
            UNSUPPORTED_DISPLAY_QTY_REASON,
        ),
        (
            OrderType::StopMarket,
            "O-STOP-DISPLAY-QTY",
            Some("0.0001"),
            UNSUPPORTED_DISPLAY_QTY_REASON,
        ),
        (
            OrderType::StopLimit,
            "O-POST-SL",
            None,
            "UNSUPPORTED_POST_ONLY",
        ),
        (
            OrderType::LimitIfTouched,
            "O-POST-TP",
            None,
            "UNSUPPORTED_POST_ONLY",
        ),
    ]
    .into_iter()
    .map(|(order_type, id, display_qty, reason)| {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
            .client_order_id(ClientOrderId::from(id))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0002"))
            .price(Price::from("57500.0"))
            .trigger_price(Price::from("57000.0"))
            .trigger_type(TriggerType::LastPrice)
            .time_in_force(TimeInForce::Gtc)
            .post_only(display_qty.is_none());

        if let Some(qty) = display_qty {
            builder.display_qty(Quantity::from(qty));
        }

        if let Some(linked_id) = linked_order_id {
            builder.linked_order_ids(vec![linked_id]);
        }

        (builder.build(), reason)
    })
    .collect()
}

fn add_test_quote_to_cache(cache: &Rc<RefCell<Cache>>, bid: &str, ask: &str) {
    let quote = QuoteTick::new(
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        Price::from(bid),
        Price::from(ask),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    cache.borrow_mut().add_quote(quote).unwrap();
}

fn add_orders_to_cache(cache: &Rc<RefCell<Cache>>, orders: &[OrderAny]) {
    for order in orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }
}

fn make_submit_list_cmd(id: &str, orders: &[OrderAny], params: Option<Params>) -> SubmitOrderList {
    let order_list = OrderList::new(
        OrderListId::from(id),
        orders[0].instrument_id(),
        orders[0].strategy_id(),
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    SubmitOrderList::new(
        orders[0].trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        orders[0].strategy_id(),
        order_list,
        orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        None,
        None,
        params,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn make_slippage_params(value: Value) -> Params {
    Params::new([("market_order_slippage_bps".to_string(), value)].into())
}

async fn collect_order_events_after_tasks(
    client: &HyperliquidExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<OrderEventAny> {
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    drain_order_events(rx)
}

fn denied_reasons(events: &[OrderEventAny]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|event| match event {
            OrderEventAny::Denied(denied) => (
                denied.client_order_id.to_string(),
                denied.reason.to_string(),
            ),
            _ => panic!("Expected OrderDenied, was {event:?}"),
        })
        .collect()
}

fn make_quote_quantity_limit_order(id: &str, order_side: OrderSide, quantity: &str) -> OrderAny {
    OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        ClientOrderId::from(id),
        order_side,
        Quantity::from(quantity),
        Price::from("56730.0"),
        TimeInForce::Gtc,
        None,
        false,
        false,
        true, // quote_quantity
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
    ))
}

fn add_test_perp_instrument_to_cache(cache: &Rc<RefCell<Cache>>) {
    let ts = UnixNanos::default();
    let instrument = InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
            .raw_symbol(Symbol::new("BTC"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USD())
            .is_inverse(false)
            .price_precision(2)
            .size_precision(5)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00001"))
            .ts_event(ts)
            .ts_init(ts)
            .build()
            .unwrap(),
    );
    cache.borrow_mut().add_instrument(instrument).unwrap();
}

fn make_submit_cmd(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::from_order(
        order,
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    )
}

fn make_submit_cmd_with_params(order: &OrderAny, params: Params) -> SubmitOrder {
    SubmitOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        OrderInitialized::from(order),
        order.exec_algorithm_id(),
        None,
        Some(params),
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    )
}

fn make_modify_cmd(order: &OrderAny, venue_order_id: Option<VenueOrderId>) -> ModifyOrder {
    ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        Some(Quantity::from("0.0002")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    )
}

#[rstest]
#[case::unsupported_symbol("BTC-USD-FUT.HYPERLIQUID", "Unsupported instrument symbol format")]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_unsupported_symbol_emits_denied(
    #[case] instrument_str: &str,
    #[case] reason_substr: &str,
) {
    // Symbol does not match -PERP, -SPOT, or HIP-4 outcome wire forms, so
    // `validate_order_submission` bails before any trading action and the client
    // emits OrderDenied. A regression that drops the suffix check would land
    // orders on a venue that cannot route them.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order_on_instrument("O-BAD-SYMBOL", InstrumentId::from(instrument_str));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let result = client.submit_order(make_submit_cmd(&order));
    result.unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert!(
        events[0].1.contains(reason_substr),
        "reason: {}",
        events[0].1,
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_raw_price_excess_decimals_emits_denied() {
    // With normalize_prices disabled, a price carrying more decimals than the
    // instrument cap cannot be signed in the venue's canonical form: the venue
    // fails signature verification and answers with a misleading wallet error.
    // The client must deny the order locally before any dispatch.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let config = HyperliquidExecutionClientConfig {
        normalize_prices: false,
        ..create_test_exec_config(addr)
    };
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    // BTC mock meta has szDecimals=5, capping prices at 1 decimal place
    let order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        ClientOrderId::from("O-RAW-PX-DENIED"),
        OrderSide::Buy,
        Quantity::from("0.0001"),
        Price::from("56730.55"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].0, order.client_order_id());
    assert!(denied[0].1.contains("56730.55"), "reason: {}", denied[0].1);
    assert!(
        denied[0].1.contains("decimal places"),
        "reason: {}",
        denied[0].1
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_raw_price_at_decimal_cap_dispatches() {
    // A raw price exactly at the instrument decimal cap is venue-signable and
    // must not be denied locally, even with six significant figures.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let config = HyperliquidExecutionClientConfig {
        normalize_prices: false,
        ..create_test_exec_config(addr)
    };
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
        ClientOrderId::from("O-RAW-PX-CAP"),
        OrderSide::Buy,
        Quantity::from("0.0001"),
        Price::from("56730.5"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert!(denied.is_empty(), "unexpected denial: {denied:?}");
    assert_eq!(*exchange_count.lock().await, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_raw_price_excess_decimals_emits_modify_denied() {
    // The modify overwrite applies command prices after the conversion guard,
    // so it must re-validate the effective replacement price: an over-cap
    // modify is rejected locally instead of dispatching an unsignable payload.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let config = HyperliquidExecutionClientConfig {
        normalize_prices: false,
        ..create_test_exec_config(addr)
    };
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = open_limit_order_in_cache(&cache, "O-MOD-RAW-DENIED", "700");
    let mut cmd = make_modify_cmd(&order, Some(VenueOrderId::from("700")));
    cmd.price = Some(Price::from("56730.55"));
    client.modify_order(cmd).unwrap();

    let rejected = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await;
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].0, order.client_order_id());
    assert!(
        rejected[0].1.contains("56730.55"),
        "reason: {}",
        rejected[0].1
    );
    assert!(
        rejected[0].1.contains("decimal places"),
        "reason: {}",
        rejected[0].1
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_raw_price_at_decimal_cap_dispatches() {
    // A modify exactly at the instrument decimal cap is venue-signable and
    // must dispatch without a local rejection.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let config = HyperliquidExecutionClientConfig {
        normalize_prices: false,
        ..create_test_exec_config(addr)
    };
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = open_limit_order_in_cache(&cache, "O-MOD-RAW-CAP", "700");
    let mut cmd = make_modify_cmd(&order, Some(VenueOrderId::from("700")));
    cmd.price = Some(Price::from("56730.5"));
    client.modify_order(cmd).unwrap();

    let rejected = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyRejected).await;
    assert!(rejected.is_empty(), "unexpected rejection: {rejected:?}");
    assert_eq!(*exchange_count.lock().await, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_after_stop_emits_denied() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    client.stop().unwrap();

    let order = make_limit_order("O-AFTER-STOP");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&order)).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert_eq!(
        denied,
        vec![(
            order.client_order_id(),
            "SUBMIT_FAILED: Hyperliquid execution client is shutting down".to_string()
        )]
    );
    assert_eq!(*exchange_count.lock().await, 0);
    assert!(
        client
            .ws_dispatch_state()
            .lookup_context(&order.client_order_id())
            .is_none()
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_after_stop_emits_denied() {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    client.stop().unwrap();

    let order = make_limit_order("O-LIST-AFTER-STOP");
    let client_order_id = order.client_order_id();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let order_list = OrderList::new(
        OrderListId::from("list-after-stop"),
        order.instrument_id(),
        order.strategy_id(),
        vec![client_order_id],
        UnixNanos::default(),
    );
    let cmd = SubmitOrderList::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order_list,
        vec![order.init_event().clone()],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order_list(cmd).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert_eq!(
        denied,
        vec![(
            client_order_id,
            "SUBMIT_FAILED: Hyperliquid execution client is shutting down".to_string()
        )]
    );
    assert_eq!(*exchange_count.lock().await, 0);
    assert!(
        client
            .ws_dispatch_state()
            .lookup_context(&client_order_id)
            .is_none()
    );
}

fn make_outcome_limit_order(id: &str, reduce_only: bool) -> OrderAny {
    OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from("+50.HYPERLIQUID"),
        ClientOrderId::from(id),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("0.5000"),
        TimeInForce::Gtc,
        None,
        false,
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
        UUID4::new(),
        UnixNanos::default(),
    ))
}

#[rstest]
#[case::single(false)]
#[case::list(true)]
#[tokio::test]
async fn test_submit_denies_unsupported_outcome_order_type(#[case] batch: bool) {
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("+50.HYPERLIQUID");
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-OUTCOME-STOP"))
        .quantity(Quantity::from("1"))
        .trigger_price(Price::from("0.5"))
        .trigger_type(TriggerType::LastPrice)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if batch {
        let list = OrderList::new(
            OrderListId::from("OL-OUTCOME-STOP"),
            instrument_id,
            order.strategy_id(),
            vec![order.client_order_id()],
            UnixNanos::default(),
        );

        client
            .submit_order_list(SubmitOrderList::new(
                order.trader_id(),
                Some(*HYPERLIQUID_CLIENT_ID),
                order.strategy_id(),
                list,
                vec![order.init_event().clone()],
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    } else {
        client
            .submit_order(SubmitOrder::from_order(
                &order,
                order.trader_id(),
                Some(*HYPERLIQUID_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
            ))
            .unwrap();
    }

    let event = rx.try_recv().unwrap();

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("Expected OrderDenied, was {event:?}");
    };

    assert_eq!(denied.client_order_id, order.client_order_id());
    assert_eq!(denied.reason, "UNSUPPORTED_ORDER_TYPE: STOP_MARKET");
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(*exchange_count.lock().await, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_denies_outcome_reduce_only() {
    // submit_order_list runs validate_order_for_hyperliquid before asset
    // resolution. An outcome order with reduce_only=true must be denied
    // without any exchange request being sent. A regression that drops
    // the validation gate from the list path would route the request to
    // the venue and rely on the venue to reject it.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from("+50.HYPERLIQUID");
    let cid = ClientOrderId::new("O-OUTCOME-LIST-RO");

    let order = make_outcome_limit_order(cid.as_str(), true);
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("outcome-ro-list"),
        instrument_id,
        strategy_id,
        vec![cid],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert_eq!(denied.len(), 1, "outcome reduce_only must be denied");
    assert_eq!(denied[0].0, cid);
    assert!(
        denied[0].1.contains("Reduce-only is not supported"),
        "reason: {}",
        denied[0].1,
    );
    assert_eq!(
        *exchange_count.lock().await,
        0,
        "no trading action should reach the venue",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_closed_order_returns_silently() {
    // Submitting an already-closed order is a no-op: no events, no trading action. A
    // regression that drops the `is_closed` early-return would re-submit
    // canceled or filled orders.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    // start() wires the emitter sender; without it, drain_denied_events would
    // be vacuous because no event could ever reach `rx`.
    client.start().unwrap();
    client.connect().await.unwrap();

    let mut order = make_limit_order("O-CLOSED");
    let account_id = AccountId::from("HYPERLIQUID-001");
    let submitted = OrderSubmitted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();
    let accepted = OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from("123"),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();
    let filled = OrderFilled::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from("123"),
        account_id,
        TradeId::new("trade-1"),
        order.order_side(),
        OrderType::Limit,
        order.quantity(),
        Price::from("56730.0"),
        Currency::USD(),
        LiquiditySide::Taker,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
        Some(Money::new(0.0, Currency::USD())),
        None,
        None,
    );
    order.apply(OrderEventAny::Filled(filled)).unwrap();
    assert!(order.is_closed(), "order should be terminal before submit");

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert!(events.is_empty(), "closed order must not emit any denial");
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_asset_index_missing_emits_denied() {
    // Order on an instrument the asset-index map does not know about.
    // `submit_order` must emit OrderDenied with the specific reason and not
    // dispatch to the venue.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_limit_order_on_instrument(
        "O-NO-ASSET",
        InstrumentId::from("NOPE-USD-PERP.HYPERLIQUID"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "INSTRUMENT_NOT_FOUND: NOPE-USD-PERP.HYPERLIQUID"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_market_no_quote_emits_denied() {
    // A MARKET order requires a cached quote to derive the slippage-adjusted
    // limit price. Without one, the client must deny so the strategy gets a
    // clear "subscribe to quote data" signal instead of a silent failure.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_market_order("O-MARKET-NO-QUOTE");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "MARKET_PRICE_UNAVAILABLE: order_type=MARKET, instrument_id=BTC-USD-PERP.HYPERLIQUID"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_submit_unsupported_time_in_force_emits_denied(#[values(false, true)] batch: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    add_test_quote_to_cache(&cache, "56800.0", "56801.0");
    let orders = make_orders_with_unsupported_time_in_force();
    add_orders_to_cache(&cache, &orders);

    if batch {
        client
            .submit_order_list(make_submit_list_cmd("OL-TIF", &orders, None))
            .unwrap();
    } else {
        for order in &orders {
            client.submit_order(make_submit_cmd(order)).unwrap();
        }
    }

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();

    let expected = orders
        .iter()
        .map(|order| {
            (
                order.client_order_id().to_string(),
                unsupported_time_in_force_reason(order),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(denied_reasons(&events), expected);
    assert_eq!(request_count, 0);
}

#[rstest]
#[case::single(None, false)]
#[case::linked(Some("OL-INSTRUCTIONS-LINKED"), true)]
#[case::unlinked(Some("OL-INSTRUCTIONS-UNLINKED"), false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_unsupported_instructions_emits_denied(
    #[case] list_id: Option<&str>,
    #[case] linked: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let config = HyperliquidExecutionClientConfig {
        include_builder_attribution: false,
        ..create_test_exec_config(addr)
    };

    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let supported =
        make_order_with_time_in_force(OrderType::Limit, OrderSide::Buy, TimeInForce::Gtc, true);
    let supported_id = supported.client_order_id();
    let instructions = orders_with_unsupported_instructions(linked.then_some(supported_id));
    let mut orders = Vec::new();
    orders.extend(list_id.map(|_| supported));
    orders.extend(instructions.iter().map(|(order, _)| order.clone()));
    add_orders_to_cache(&cache, &orders);

    if let Some(list_id) = list_id {
        client
            .submit_order_list(make_submit_list_cmd(list_id, &orders, None))
            .unwrap();
    } else {
        for order in &orders {
            client.submit_order(make_submit_cmd(order)).unwrap();
        }
    }

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    client.disconnect().await.unwrap();
    let request_count = *state.exchange_request_count.lock().await;
    let action = state.last_exchange_action.lock().await.clone();
    let mut expected = instructions
        .iter()
        .map(|(order, reason)| (order.client_order_id().to_string(), (*reason).to_string()))
        .collect::<Vec<_>>();

    if let Some(list_id) = list_id
        && linked
    {
        expected.push((
            supported_id.to_string(),
            format!("ORDER_LIST_DENIED: {list_id}"),
        ));
    }

    if list_id.is_some() && !linked {
        assert_eq!(request_count, 1);
        assert_eq!(
            action,
            Some(json!({
                "type": "order",
                "orders": [{
                    "a": 0,
                    "b": true,
                    "p": "56730",
                    "s": "0.0001",
                    "r": false,
                    "t": {"limit": {"tif": "Alo"}},
                    "c": Cloid::from_client_order_id(supported_id).to_hex(),
                }],
                "grouping": "na",
            }))
        );
        let (denied, supported_events) = events.split_at(expected.len());
        assert_eq!(denied_reasons(denied), expected);
        assert!(
            matches!(
                supported_events,
                [OrderEventAny::Submitted(submitted)]
                    if submitted.client_order_id == supported_id
            ),
            "{supported_events:?}"
        );
    } else {
        assert_eq!(request_count, 0);
        assert_eq!(action, None);
        assert_eq!(denied_reasons(&events), expected);
    }
}

#[rstest]
#[tokio::test]
async fn test_raw_order_any_unsupported_instructions_sends_no_request() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;
    let mut ws = connect_direct_submit_ws(addr, true).await.unwrap();
    let supported =
        make_order_with_time_in_force(OrderType::Limit, OrderSide::Buy, TimeInForce::Gtc, true);

    for (order, reason) in orders_with_unsupported_instructions(None) {
        let id = order.client_order_id();
        let orders = [&supported, &order];
        let http_single = signer.submit_order_from_order_any(&order).await;
        let http_list = signer.submit_orders(&orders).await;
        let ws_list = ws.submit_orders(&signer, &orders).await;
        let converted = order_to_hyperliquid_request_with_asset(&order, 0, 1, true, 50);
        let client_reason = format!("bad request: {reason}");

        assert_eq!(http_single.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(http_list.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(ws_list.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(
            converted
                .unwrap_err()
                .downcast::<OrderDeniedReason>()
                .unwrap()
                .to_string(),
            reason,
            "{id}"
        );
        assert_eq!(signer.cached_client_order_id_cloid(&id), None);
    }

    ws.disconnect().await.unwrap();

    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(
        signer.cached_client_order_id_cloid(&supported.client_order_id()),
        None
    );
}

#[rstest]
#[tokio::test]
async fn test_raw_submit_unsupported_time_in_force_sends_no_request() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;

    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.connect().await.unwrap();

    for order in make_orders_with_unsupported_time_in_force() {
        let http_single = signer.submit_order_from_order_any(&order).await;
        let http_list = signer.submit_orders(&[&order]).await;
        let ws_single = ws_client
            .submit_order(
                &signer,
                order.instrument_id(),
                order.client_order_id(),
                order.order_side(),
                order.order_type(),
                order.quantity(),
                order.time_in_force(),
                order.price(),
                order.trigger_price(),
                order.is_post_only(),
                order.is_reduce_only(),
            )
            .await;
        let ws_list = ws_client.submit_orders(&signer, &[&order]).await;
        let converted = order_to_hyperliquid_request_with_asset(&order, 0, 1, true, 50);

        let reason = unsupported_time_in_force_reason(&order);
        let client_reason = format!("bad request: {reason}");
        let id = order.client_order_id();
        assert_eq!(http_single.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(http_list.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(ws_single.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(ws_list.unwrap_err().to_string(), client_reason, "{id}");
        assert_eq!(converted.unwrap_err().to_string(), reason, "{id}");
    }

    let request_count = *state.exchange_request_count.lock().await;
    ws_client.disconnect().await.unwrap();
    assert_eq!(request_count, 0);
}

#[rstest]
#[tokio::test]
async fn test_raw_replace_unsupported_time_in_force_sends_no_request() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let signer = create_test_trade_signer(addr).await;

    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.connect().await.unwrap();

    let price = Price::from("57001.0");
    let venue_order_id = Some(VenueOrderId::from("12345"));

    for order in make_orders_with_unsupported_time_in_force() {
        let http_result = signer
            .modify_order(
                order.instrument_id(),
                venue_order_id,
                order.order_side(),
                order.order_type(),
                price,
                order.quantity(),
                order.trigger_price(),
                order.is_reduce_only(),
                order.is_post_only(),
                order.time_in_force(),
                None,
            )
            .await;
        let ws_result = ws_client
            .modify_order(
                &signer,
                order.instrument_id(),
                venue_order_id,
                order.order_side(),
                order.order_type(),
                price,
                order.quantity(),
                order.trigger_price(),
                order.is_reduce_only(),
                order.is_post_only(),
                order.time_in_force(),
                None,
            )
            .await;

        let reason = format!("bad request: {}", unsupported_time_in_force_reason(&order));
        let id = order.client_order_id();
        assert_eq!(http_result.unwrap_err().to_string(), reason, "{id}");
        assert_eq!(ws_result.unwrap_err().to_string(), reason, "{id}");
    }

    let request_count = *state.exchange_request_count.lock().await;
    ws_client.disconnect().await.unwrap();
    assert_eq!(request_count, 0);
}

#[rstest]
#[case::market(OrderType::Market, None, json!({"limit": {"tif": "Ioc"}}))]
#[case::stop_market(OrderType::StopMarket, Some("57000"), trigger_kind(true, "sl"))]
#[case::market_if_touched(OrderType::MarketIfTouched, Some("57000"), trigger_kind(true, "tp"))]
#[case::alo_limit(OrderType::Limit, None, json!({"limit": {"tif": "Alo"}}))]
#[case::stop_limit(OrderType::StopLimit, Some("57000"), trigger_kind(false, "sl"))]
#[case::limit_if_touched(OrderType::LimitIfTouched, Some("57000"), trigger_kind(false, "tp"))]
#[tokio::test]
async fn test_raw_order_post_only(
    #[case] order_type: OrderType,
    #[case] trigger_price: Option<&str>,
    #[case] kind: Value,
    #[values(false, true)] websocket: bool,
    #[values(false, true)] modify: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut signer = create_test_trade_signer(addr).await;
    signer.set_include_builder_attribution(false);
    let ws = connect_direct_submit_ws(addr, websocket).await;

    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let client_order_id = ClientOrderId::new("O-RAW-POST-ONLY");
    let venue_order_id = modify.then(|| VenueOrderId::from("12345"));
    let price = Price::from("56780.0");
    let trigger_price = trigger_price.map(Price::from);
    let quantity = Quantity::from("0.00023");
    let is_limit = order_type == OrderType::Limit;
    let unsupported_post_only = Some("bad request: UNSUPPORTED_POST_ONLY");

    let cases = [
        (
            TimeInForce::Fok,
            true,
            Some("bad request: UNSUPPORTED_TIME_IN_FORCE: FOK"),
        ),
        (
            TimeInForce::Ioc,
            true,
            if matches!(
                order_type,
                OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
            ) {
                Some("bad request: UNSUPPORTED_TIME_IN_FORCE: IOC")
            } else {
                unsupported_post_only
            },
        ),
        (
            TimeInForce::Gtc,
            true,
            if is_limit {
                None
            } else {
                unsupported_post_only
            },
        ),
    ]
    .into_iter()
    .chain((!is_limit).then_some((TimeInForce::Gtc, false, None)));

    for (time_in_force, post_only, expected_error) in cases {
        let result = match (&ws, venue_order_id) {
            (Some(ws), Some(oid)) => {
                ws.modify_order(
                    &signer,
                    instrument_id,
                    Some(oid),
                    OrderSide::Sell,
                    order_type,
                    price,
                    quantity,
                    trigger_price,
                    true,
                    post_only,
                    time_in_force,
                    Some(client_order_id),
                )
                .await
            }
            (None, Some(oid)) => {
                signer
                    .modify_order(
                        instrument_id,
                        Some(oid),
                        OrderSide::Sell,
                        order_type,
                        price,
                        quantity,
                        trigger_price,
                        true,
                        post_only,
                        time_in_force,
                        Some(client_order_id),
                    )
                    .await
            }
            (Some(ws), None) => ws
                .submit_order(
                    &signer,
                    instrument_id,
                    client_order_id,
                    OrderSide::Sell,
                    order_type,
                    quantity,
                    time_in_force,
                    Some(price),
                    trigger_price,
                    post_only,
                    true,
                )
                .await
                .map(|_| ()),
            (None, None) => signer
                .submit_order(
                    instrument_id,
                    client_order_id,
                    OrderSide::Sell,
                    order_type,
                    quantity,
                    time_in_force,
                    Some(price),
                    trigger_price,
                    post_only,
                    true,
                )
                .await
                .map(|_| ()),
        };

        let action = state.last_exchange_action.lock().await.take();
        let error = result.err().map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            expected_error,
            "{order_type} {time_in_force}"
        );

        if expected_error.is_some() {
            assert_eq!(action, None);
            assert_eq!(signer.cached_client_order_id_cloid(&client_order_id), None);
        } else {
            let order = json!({
                "a": 0, "b": false, "p": "56780", "s": "0.00023", "r": true,
                "t": kind,
                "c": Cloid::from_client_order_id(client_order_id).to_hex(),
            });

            let expected_action = if modify {
                json!({"type": "modify", "oid": 12345, "order": order})
            } else {
                json!({"type": "order", "grouping": "na", "orders": [order]})
            };

            assert_eq!(action, Some(expected_action));
        }

        assert_eq!(
            *state.exchange_request_count.lock().await,
            usize::from(expected_error.is_none())
        );
    }

    if let Some(mut ws) = ws {
        ws.disconnect().await.unwrap();
    }
}

#[rstest]
#[case::limit_gtc(OrderType::Limit, TimeInForce::Gtc, false, "56730", json!({"limit": {"tif": "Gtc"}}))]
#[case::limit_ioc(OrderType::Limit, TimeInForce::Ioc, false, "56730", json!({"limit": {"tif": "Ioc"}}))]
#[case::limit_post_only(OrderType::Limit, TimeInForce::Gtc, true, "56730", json!({"limit": {"tif": "Alo"}}))]
#[case::market_gtc(OrderType::Market, TimeInForce::Gtc, false, "57085", json!({"limit": {"tif": "Ioc"}}))]
#[case::market_ioc(OrderType::Market, TimeInForce::Ioc, false, "57085", json!({"limit": {"tif": "Ioc"}}))]
#[case::stop_market_gtc(
    OrderType::StopMarket,
    TimeInForce::Gtc,
    false,
    "57285",
    trigger_kind(true, "sl")
)]
#[case::stop_market_ioc(
    OrderType::StopMarket,
    TimeInForce::Ioc,
    false,
    "57285",
    trigger_kind(true, "sl")
)]
#[case::touched_market_gtc(
    OrderType::MarketIfTouched,
    TimeInForce::Gtc,
    false,
    "57285",
    trigger_kind(true, "tp")
)]
#[case::touched_market_ioc(
    OrderType::MarketIfTouched,
    TimeInForce::Ioc,
    false,
    "57285",
    trigger_kind(true, "tp")
)]
#[case::stop_limit_gtc(
    OrderType::StopLimit,
    TimeInForce::Gtc,
    false,
    "56730",
    trigger_kind(false, "sl")
)]
#[case::touched_limit_gtc(
    OrderType::LimitIfTouched,
    TimeInForce::Gtc,
    false,
    "57500",
    trigger_kind(false, "tp")
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_supported_time_in_force_payload(
    #[case] order_type: OrderType,
    #[case] time_in_force: TimeInForce,
    #[case] post_only: bool,
    #[case] price: &str,
    #[case] kind: Value,
    #[values(false, true)] batch: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    add_test_quote_to_cache(&cache, "56800.0", "56801.0");
    let order = make_order_with_time_in_force(order_type, OrderSide::Buy, time_in_force, post_only);
    add_orders_to_cache(&cache, std::slice::from_ref(&order));

    if batch {
        client
            .submit_order_list(make_submit_list_cmd(
                "OL-TIF",
                std::slice::from_ref(&order),
                None,
            ))
            .unwrap();
    } else {
        client.submit_order(make_submit_cmd(&order)).unwrap();
    }

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let request_count = *state.exchange_request_count.lock().await;
    let action = state.last_exchange_action.lock().await.clone().unwrap();
    client.disconnect().await.unwrap();

    assert_eq!(request_count, 1);
    assert_eq!(
        action["orders"],
        json!([{
            "a": 0,
            "b": true,
            "p": price,
            "s": "0.0001",
            "r": false,
            "t": kind,
            "c": Cloid::from_client_order_id(order.client_order_id()).to_hex(),
        }])
    );
    assert!(
        matches!(
            events.first(),
            Some(OrderEventAny::Submitted(event)) if event.client_order_id == order.client_order_id()
        ),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, OrderEventAny::Denied(_) | OrderEventAny::Rejected(_))),
        "{events:?}"
    );
}

fn trigger_kind(is_market: bool, tpsl: &str) -> Value {
    json!({"trigger": {"isMarket": is_market, "triggerPx": "57000", "tpsl": tpsl}})
}

const SLIPPAGE_PRICE_REASON: &str =
    "VALIDATION_FAILED: derived limit price must be positive after slippage and rounding, was 0";

#[rstest]
#[case::exceeds_u32(json!(4_294_967_346_u64), "market_order_slippage_bps exceeds u32 range")]
#[case::above_u32_max(json!(4_294_967_296_u64), "market_order_slippage_bps exceeds u32 range")]
#[case::negative(json!(-5), "market_order_slippage_bps must be an unsigned integer")]
#[case::string(json!("50"), "market_order_slippage_bps must be an unsigned integer")]
#[case::fraction(json!(50.5), "market_order_slippage_bps must be an unsigned integer")]
#[tokio::test]
async fn test_submit_invalid_slippage_override_emits_denied(
    #[case] value: Value,
    #[case] detail: &str,
    #[values(OrderType::Market, OrderType::StopMarket, OrderType::Limit)] order_type: OrderType,
    #[values(false, true)] batch: bool,
) {
    let order = make_order_with_time_in_force(order_type, OrderSide::Buy, TimeInForce::Gtc, false);
    let (events, action) = submit_with_slippage(&order, Some(value), 50, "56800.0", batch).await;

    assert_eq!(
        denied_reasons(&events),
        [(
            order.client_order_id().to_string(),
            format!("VALIDATION_FAILED: {detail}")
        )]
    );
    assert_eq!(action, None);
}

#[rstest]
#[case::market_buy_ordinary(OrderType::Market, OrderSide::Buy, 300, Some("58505"))]
#[case::market_sell_limit(OrderType::Market, OrderSide::Sell, 9_999, Some("5.6"))]
#[case::market_sell_over(OrderType::Market, OrderSide::Sell, 10_000, None)]
#[case::market_buy_over(OrderType::Market, OrderSide::Buy, 10_000, Some("113600"))]
#[case::market_buy_limit(OrderType::Market, OrderSide::Buy, u32::MAX, Some("24396000000"))]
#[case::stop_sell_ordinary(OrderType::StopMarket, OrderSide::Sell, 300, Some("55290"))]
#[case::stop_sell_limit(OrderType::StopMarket, OrderSide::Sell, 9_999, Some("5.7"))]
#[case::stop_sell_over(OrderType::StopMarket, OrderSide::Sell, 10_000, None)]
#[case::stop_buy_over(OrderType::StopMarket, OrderSide::Buy, 10_000, Some("114000"))]
#[case::stop_buy_limit(OrderType::StopMarket, OrderSide::Buy, u32::MAX, Some("24481370582"))]
#[case::touched_sell_over(OrderType::MarketIfTouched, OrderSide::Sell, 10_000, None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_slippage_requires_positive_price(
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] slippage_bps: u32,
    #[case] expected_price: Option<&str>,
    #[values(false, true)] configured: bool,
    #[values(false, true)] batch: bool,
) {
    let order = make_order_with_time_in_force(order_type, side, TimeInForce::Gtc, false);

    let (value, config_bps) = if configured {
        (None, slippage_bps)
    } else {
        (Some(json!(slippage_bps)), 50)
    };

    let (events, action) = submit_with_slippage(&order, value, config_bps, "56800.0", batch).await;

    if let Some(price) = expected_price {
        let kind = if order_type == OrderType::Market {
            json!({"limit": {"tif": "Ioc"}})
        } else {
            trigger_kind(true, "sl")
        };

        assert_eq!(
            action.unwrap()["orders"],
            json!([{
                "a": 0,
                "b": side == OrderSide::Buy,
                "p": price,
                "s": "0.0001",
                "r": false,
                "t": kind,
                "c": Cloid::from_client_order_id(order.client_order_id()).to_hex(),
            }])
        );
        assert!(matches!(events.first(), Some(OrderEventAny::Submitted(_))));
    } else {
        assert_eq!(
            denied_reasons(&events),
            [(
                order.client_order_id().to_string(),
                SLIPPAGE_PRICE_REASON.to_string()
            )]
        );
        assert_eq!(action, None);
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_slippage_price_rounded_to_zero_emits_denied(
    #[values(false, true)] batch: bool,
) {
    let order =
        make_order_with_time_in_force(OrderType::Market, OrderSide::Sell, TimeInForce::Gtc, false);
    let (events, action) = submit_with_slippage(&order, None, 50, "0.1", batch).await;

    assert_eq!(
        denied_reasons(&events),
        [(
            order.client_order_id().to_string(),
            SLIPPAGE_PRICE_REASON.to_string()
        )]
    );
    assert_eq!(action, None);
}

async fn submit_with_slippage(
    order: &OrderAny,
    override_value: Option<Value>,
    config_bps: u32,
    bid: &str,
    batch: bool,
) -> (Vec<OrderEventAny>, Option<Value>) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let config = HyperliquidExecutionClientConfig {
        market_order_slippage_bps: config_bps,
        ..create_test_exec_config(addr)
    };

    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    add_test_quote_to_cache(&cache, bid, "56801.0");
    add_orders_to_cache(&cache, std::slice::from_ref(order));
    let params = override_value.map(make_slippage_params);

    if batch {
        client
            .submit_order_list(make_submit_list_cmd(
                "OL-SLIPPAGE",
                std::slice::from_ref(order),
                params,
            ))
            .unwrap();
    } else {
        let cmd = params.map_or_else(
            || make_submit_cmd(order),
            |params| make_submit_cmd_with_params(order, params),
        );
        client.submit_order(cmd).unwrap();
    }

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let action = state.last_exchange_action.lock().await.clone();
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();
    assert_eq!(request_count, usize::from(action.is_some()));

    (events, action)
}

#[rstest]
#[case::sell_over(OrderSide::Sell, 10_000, false)]
#[case::buy_limit(OrderSide::Buy, u32::MAX, true)]
#[tokio::test]
async fn test_raw_submit_slippage_requires_positive_price(
    #[case] side: OrderSide,
    #[case] slippage_bps: u32,
    #[case] is_sent: bool,
    #[values(OrderType::StopMarket, OrderType::MarketIfTouched)] order_type: OrderType,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut signer = create_test_trade_signer(addr).await;
    signer.set_market_order_slippage_bps(slippage_bps);

    let mut ws_client = HyperliquidWebSocketClient::new(
        Some(format!("ws://{addr}/ws")),
        HyperliquidEnvironment::Mainnet,
        None,
        TransportBackend::default(),
        None,
    );

    ws_client.connect().await.unwrap();
    let order = make_order_with_time_in_force(order_type, side, TimeInForce::Gtc, false);
    let mut errors = Vec::new();
    let mut prices = Vec::new();

    for path in 0..4 {
        *state.last_exchange_action.lock().await = None;

        let error = match path {
            0 => signer.submit_order_from_order_any(&order).await.err(),
            1 => signer.submit_orders(&[&order]).await.err(),
            2 => ws_client
                .submit_order(
                    &signer,
                    order.instrument_id(),
                    order.client_order_id(),
                    order.order_side(),
                    order.order_type(),
                    order.quantity(),
                    order.time_in_force(),
                    order.price(),
                    order.trigger_price(),
                    order.is_post_only(),
                    order.is_reduce_only(),
                )
                .await
                .err(),
            _ => ws_client.submit_orders(&signer, &[&order]).await.err(),
        };

        errors.extend(error.map(|e| e.to_string()));
        let action = state.last_exchange_action.lock().await.clone();
        prices.extend(action.map(|action| action["orders"][0]["p"].clone()));
    }

    let converted = order_to_hyperliquid_request_with_asset(&order, 0, 1, true, slippage_bps);
    ws_client.disconnect().await.unwrap();

    if is_sent {
        assert_eq!(prices, vec![json!("24481370582"); 4]);
        assert_eq!(converted.unwrap().price.to_string(), "24481370582");
    } else {
        let reason = SLIPPAGE_PRICE_REASON;
        assert_eq!(errors, vec![format!("bad request: {reason}"); 4]);
        assert!(prices.is_empty(), "{prices:?}");
        assert_eq!(converted.unwrap_err().to_string(), reason);
    }
}

fn make_linked_exit(
    order_type: OrderType,
    id: &str,
    linked_id: &str,
    parent_id: Option<&str>,
    time_in_force: TimeInForce,
    reduce_only: bool,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .client_order_id(ClientOrderId::from(id))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.0001"))
        .price(Price::from("50000.0"))
        .trigger_price(Price::from("51000.0"))
        .trigger_type(TriggerType::LastPrice)
        .time_in_force(time_in_force)
        .reduce_only(reduce_only)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![ClientOrderId::from(linked_id)]);

    if let Some(parent_id) = parent_id {
        builder.parent_order_id(ClientOrderId::from(parent_id));
    }

    if time_in_force == TimeInForce::Gtd {
        builder.expire_time(UnixNanos::from(4_102_444_800_000_000_000));
    }

    builder.build()
}

#[rstest]
#[case::bracket_limit_stop(true, OrderType::StopLimit, TimeInForce::Gtd, true, None)]
#[case::bracket_market_stop(true, OrderType::StopMarket, TimeInForce::Fok, true, None)]
#[case::bracket_ungrouped_children(true, OrderType::StopLimit, TimeInForce::Ioc, false, None)]
#[case::bracket_unpriced_stop(true, OrderType::StopMarket, TimeInForce::Gtc, true, Some(10_000))]
#[case::exit_pair(false, OrderType::StopLimit, TimeInForce::Gtd, true, None)]
#[tokio::test]
async fn test_submit_linked_order_list_with_unsupported_stop_denies_all(
    #[case] has_entry: bool,
    #[case] stop_type: OrderType,
    #[case] stop_time_in_force: TimeInForce,
    #[case] reduce_only: bool,
    #[case] slippage_bps: Option<u32>,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let parent_id = has_entry.then_some("O-ENTRY");
    let mut orders = vec![
        make_linked_exit(
            OrderType::Limit,
            "O-TP",
            "O-SL",
            parent_id,
            TimeInForce::Gtc,
            reduce_only,
        ),
        make_linked_exit(
            stop_type,
            "O-SL",
            "O-TP",
            parent_id,
            stop_time_in_force,
            reduce_only,
        ),
    ];

    if has_entry {
        let entry = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
            .client_order_id(ClientOrderId::from("O-ENTRY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0001"))
            .price(Price::from("56730.0"))
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![
                ClientOrderId::from("O-TP"),
                ClientOrderId::from("O-SL"),
            ])
            .build();
        orders.insert(0, entry);
    }

    add_orders_to_cache(&cache, &orders);
    client
        .submit_order_list(make_submit_list_cmd(
            "OL-LINKED",
            &orders,
            slippage_bps.map(|value| make_slippage_params(json!(value))),
        ))
        .unwrap();

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();

    let list_reason = "ORDER_LIST_DENIED: OL-LINKED".to_string();

    let stop_reason = if slippage_bps.is_some() {
        SLIPPAGE_PRICE_REASON.to_string()
    } else {
        format!("UNSUPPORTED_TIME_IN_FORCE: {stop_time_in_force}")
    };

    let mut expected = vec![("O-SL".to_string(), stop_reason)];
    expected.extend(parent_id.map(|id| (id.to_string(), list_reason.clone())));
    expected.push(("O-TP".to_string(), list_reason));
    assert_eq!(denied_reasons(&events), expected);
    assert_eq!(request_count, 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_linked_by_ids_only_denies_all() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let orders = [
        ("O-FIRST", "O-SECOND", TimeInForce::Fok),
        ("O-SECOND", "O-FIRST", TimeInForce::Gtc),
    ]
    .map(|(order_id, linked_id, time_in_force)| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
            .client_order_id(ClientOrderId::from(order_id))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0001"))
            .price(Price::from("56730.0"))
            .time_in_force(time_in_force)
            .linked_order_ids(vec![ClientOrderId::from(linked_id)])
            .build()
    });

    add_orders_to_cache(&cache, &orders);
    client
        .submit_order_list(make_submit_list_cmd("OL-IDS", &orders, None))
        .unwrap();

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();

    assert_eq!(
        denied_reasons(&events),
        [
            (
                "O-FIRST".to_string(),
                "UNSUPPORTED_TIME_IN_FORCE: FOK".to_string()
            ),
            (
                "O-SECOND".to_string(),
                "ORDER_LIST_DENIED: OL-IDS".to_string()
            ),
        ]
    );
    assert_eq!(request_count, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_unlinked_order_list_denies_only_failing_member() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let orders = [
        make_order_with_time_in_force(OrderType::Limit, OrderSide::Buy, TimeInForce::Gtd, true),
        make_order_with_time_in_force(OrderType::Limit, OrderSide::Buy, TimeInForce::Gtc, false),
    ];

    add_orders_to_cache(&cache, &orders);
    client
        .submit_order_list(make_submit_list_cmd("OL-UNLINKED", &orders, None))
        .unwrap();

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let sent = sent_order_cloids(&state).await;
    client.disconnect().await.unwrap();

    assert_eq!(
        denied_reasons(&events[..1]),
        [(
            orders[0].client_order_id().to_string(),
            "UNSUPPORTED_TIME_IN_FORCE: GTD".to_string()
        )]
    );
    assert!(matches!(
        &events[1],
        OrderEventAny::Submitted(event) if event.client_order_id == orders[1].client_order_id()
    ));
    assert_eq!(
        sent,
        [Cloid::from_client_order_id(orders[1].client_order_id()).to_hex()]
    );
}

#[rstest]
#[case::exceeds_u32(
    json!(4_294_967_346_u64),
    "Order conversion failed for modify: VALIDATION_FAILED: market_order_slippage_bps exceeds \
     u32 range"
)]
#[case::non_positive(
    json!(10_000),
    "Order conversion failed for modify: VALIDATION_FAILED: derived limit price must be positive \
     after slippage and rounding, was 0"
)]
#[tokio::test]
async fn test_modify_invalid_slippage_override_emits_modify_denied(
    #[case] value: Value,
    #[case] reason: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_order_with_time_in_force(
        OrderType::StopMarket,
        OrderSide::Sell,
        TimeInForce::Gtc,
        false,
    );
    add_orders_to_cache(&cache, std::slice::from_ref(&order));
    let mut cmd = make_modify_cmd(&order, Some(VenueOrderId::from("700")));
    cmd.price = None;
    cmd.trigger_price = Some(Price::from("56900.0"));
    cmd.params = Some(make_slippage_params(value));
    client.modify_order(cmd).unwrap();

    let events = collect_order_events_after_tasks(&client, &mut rx).await;
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();

    let [OrderEventAny::ModifyDenied(denied)] = events.as_slice() else {
        panic!("Expected one OrderModifyDenied, was {events:?}");
    };

    assert_eq!(denied.client_order_id, order.client_order_id());
    assert_eq!(denied.reason, reason);
    assert_eq!(request_count, 0);
}

#[rstest]
#[case::default_slippage(None, "56516")]
#[case::valid_override(Some(json!(300)), "55096")]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_stop_market_slippage_payload(
    #[case] value: Option<Value>,
    #[case] expected_price: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_order_with_time_in_force(
        OrderType::StopMarket,
        OrderSide::Sell,
        TimeInForce::Gtc,
        false,
    );
    add_orders_to_cache(&cache, std::slice::from_ref(&order));
    let mut cmd = make_modify_cmd(&order, Some(VenueOrderId::from("700")));
    cmd.price = None;
    cmd.trigger_price = Some(Price::from("56800.0"));
    cmd.params = value.map(make_slippage_params);
    client.modify_order(cmd).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let action = state.last_exchange_action.lock().await.clone().unwrap();
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();

    assert_eq!(request_count, 1);
    assert_eq!(action["type"], "modify");
    assert_eq!(action["oid"], 700);
    assert_eq!(
        action["order"],
        json!({
            "a": 0,
            "b": false,
            "p": expected_price,
            "s": "0.0002",
            "r": false,
            "t": {"trigger": {"isMarket": true, "triggerPx": "56800", "tpsl": "sl"}},
            "c": Cloid::from_client_order_id(order.client_order_id()).to_hex(),
        })
    );
}

#[rstest]
#[case::post_only_gtd(OrderType::Limit, TimeInForce::Gtd, true, None, json!({"limit": {"tif": "Alo"}}))]
#[case::stop_limit_gtd(
    OrderType::StopLimit,
    TimeInForce::Gtd,
    false,
    None,
    trigger_kind(false, "sl")
)]
#[case::post_only_stop_limit(
    OrderType::StopLimit,
    TimeInForce::Gtc,
    true,
    None,
    trigger_kind(false, "sl")
)]
#[case::display_qty_limit(
    OrderType::Limit,
    TimeInForce::Gtc,
    false,
    Some("0.00005"),
    json!({"limit": {"tif": "Gtc"}})
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_working_order_with_unsupported_instructions_dispatches(
    #[case] order_type: OrderType,
    #[case] time_in_force: TimeInForce,
    #[case] post_only: bool,
    #[case] display_qty: Option<&str>,
    #[case] kind: Value,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_order_with_time_in_force(order_type, OrderSide::Buy, time_in_force, post_only);
    let mut init = OrderInitialized::from(&order);
    init.display_qty = display_qty.map(Quantity::from);
    let order = OrderAny::try_from(init).unwrap();
    add_orders_to_cache(&cache, std::slice::from_ref(&order));
    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("700"))))
        .unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let action = state.last_exchange_action.lock().await.clone();
    let request_count = *state.exchange_request_count.lock().await;
    client.disconnect().await.unwrap();

    assert_eq!(request_count, 1);
    assert_eq!(
        action,
        Some(json!({
            "type": "modify",
            "oid": 700,
            "order": {
                "a": 0,
                "b": true,
                "p": "56800",
                "s": "0.0002",
                "r": false,
                "t": kind,
                "c": Cloid::from_client_order_id(order.client_order_id()).to_hex(),
            }
        }))
    );
}

#[rstest]
#[case::buy_converts_at_ask(OrderSide::Buy, "100", "0.00398")]
#[case::sell_converts_at_bid(OrderSide::Sell, "100", "0.004")]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_quote_quantity_converts_size_from_cached_quote(
    #[case] order_side: OrderSide,
    #[case] quantity: &str,
    #[case] expected_size: &str,
) {
    // Hyperliquid takes a base `s` for every order, so an unconverted quote
    // amount would rest on the venue as that many base units (100 USDC
    // resting as 100 BTC).
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("25000.0"), // bid
        Price::from("25100.0"), // ask
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let order = make_quote_quantity_limit_order("O-QUOTE-QTY", order_side, quantity);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(15),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("an order action should have been sent");
    let size = action["orders"][0]["s"]
        .as_str()
        .expect("size field on order action");
    assert_eq!(size, expected_size);

    // Quote-quantity orders keep flowing through the untracked dispatch path:
    // venue fills arrive in base units, so no context may be registered.
    let denied = drain_denied_events(&client, &mut rx).await;
    assert!(denied.is_empty(), "unexpected denial: {denied:?}");
    assert!(
        client
            .ws_dispatch_state()
            .lookup_context(&order.client_order_id())
            .is_none()
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_quote_quantity_no_quote_emits_denied() {
    // Without a cached quote there is no reference price to convert with, and
    // the client must deny rather than let the quote amount rest as a base size.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    add_test_perp_instrument_to_cache(&cache);

    let order = make_quote_quantity_limit_order("O-QUOTE-NO-QTY", OrderSide::Buy, "100");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "MARKET_PRICE_UNAVAILABLE: order_type=LIMIT, instrument_id=BTC-USD-PERP.HYPERLIQUID"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_quote_quantity_no_instrument_emits_denied() {
    // The conversion rounds to the instrument's size precision, so a missing
    // instrument cannot produce a venue-valid base size either.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("25000.0"),
        Price::from("25100.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let order = make_quote_quantity_limit_order("O-QUOTE-NO-INST", OrderSide::Buy, "100");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "INSTRUMENT_NOT_FOUND: BTC-USD-PERP.HYPERLIQUID"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_quote_quantity_converts_size_from_cached_quote() {
    // The order-list path builds requests through `order_request`, a separate
    // call site from `submit_order`, so it must convert as well.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("25000.0"), // bid
        Price::from("25100.0"), // ask
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let cid = ClientOrderId::new("O-QUOTE-LIST");

    let order = make_quote_quantity_limit_order(cid.as_str(), OrderSide::Buy, "100");
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("quote-qty-list"),
        instrument_id,
        strategy_id,
        vec![cid],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(15),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("an order action should have been sent");
    let size = action["orders"][0]["s"]
        .as_str()
        .expect("size field on order action");
    assert_eq!(size, "0.00398");

    let denied = drain_denied_events(&client, &mut rx).await;
    assert!(denied.is_empty(), "unexpected denial: {denied:?}");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_quote_quantity_zero_converted_size_emits_denied() {
    // A quote amount smaller than one size increment at the conversion price
    // rounds to a zero base size: submitting `s: 0` can never be valid, so the
    // client must deny locally with a clear reason.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("25000.0"),
        Price::from("25100.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let order = make_quote_quantity_limit_order("O-QUOTE-ZERO", OrderSide::Buy, "0.1");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "VALIDATION_FAILED: Quote-denominated quantity 0.1 converts to a zero base size at the instrument size precision"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_quote_quantity_zero_price_quote_emits_denied() {
    // A degenerate cached quote with a zero side price cannot convert; the
    // conversion failure must surface as a local denial, never a raw size.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("0.0"),
        Price::from("0.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let order = make_quote_quantity_limit_order("O-QUOTE-ZERO-PX", OrderSide::Buy, "100");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let events = drain_denied_events(&client, &mut rx).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "VALIDATION_FAILED: Quote-denominated quantity conversion failed: `last_price` was zero when calculating base quantity"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_quote_quantity_emits_denied() {
    // A modify replaces a base-denominated size, which a quote target cannot
    // reconcile against, so the modify must be rejected locally.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = make_quote_quantity_limit_order("O-QUOTE-MODIFY", OrderSide::Buy, "100");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("12345"))))
        .unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await;
    assert_eq!(events.len(), 1, "expected one OrderModifyDenied");
    assert_eq!(events[0].0, order.client_order_id());
    assert_eq!(
        events[0].1,
        "quote-denominated quantity orders cannot be modified; cancel and resubmit"
    );
    assert_eq!(*exchange_count.lock().await, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::gtc(TimeInForce::Gtc)]
#[case::ioc(TimeInForce::Ioc)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_market_order_uses_resolved_slippage_from_params(#[case] tif: TimeInForce) {
    // Submitting a MARKET order with `Params{"market_order_slippage_bps": 50}`
    // overrides the config default (50 in test config; pick a value clearly
    // distinct so the action's price reflects the override). The action sent
    // to the mock should derive the limit price from the cached quote using
    // the overridden bps. This closes the only weak branch in
    // `resolve_slippage_bps`.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let bid = Price::from("50000.0");
    let ask = Price::from("50100.0");
    let quote = QuoteTick::new(
        instrument_id,
        bid,
        ask,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-MARKET-PARAMS"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.0001"))
        .time_in_force(tif)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let params = Params::new([("market_order_slippage_bps".to_string(), json!(2000_u64))].into());
    client
        .submit_order(make_submit_cmd_with_params(&order, params))
        .unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("an order action should have been sent");
    let price = action["orders"][0]["p"]
        .as_str()
        .expect("price field on order action")
        .parse::<f64>()
        .expect("parse price");

    // Buy with 2000 bps slippage on ask 50100 produces a limit far above ask.
    // 50000 (default 50 bps) would be ~50125; 2000 bps yields ~61122 after
    // rounding. The exact value depends on price-precision rounding, but it
    // must be substantially higher than the 50-bps default.
    assert_eq!(action["orders"][0]["t"]["limit"]["tif"], "Ioc");
    assert!(
        price > 55_000.0,
        "params override should produce a much wider limit; got {price}",
    );

    client.disconnect().await.unwrap();
}

fn open_limit_order_with_filled_qty(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: &str,
    venue_order_id: &str,
    filled_qty: Quantity,
) -> OrderAny {
    let account_id = AccountId::from("HYPERLIQUID-001");
    let mut order = make_limit_order(client_order_id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submitted = OrderSubmitted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .expect("submitted transition");

    let accepted = OrderAccepted::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from(venue_order_id),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    );
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .expect("accepted transition");

    if filled_qty.is_positive() {
        let filled = OrderFilled::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from(venue_order_id),
            account_id,
            TradeId::new("trade-partial"),
            order.order_side(),
            OrderType::Limit,
            filled_qty,
            Price::from("56730.0"),
            Currency::USD(),
            LiquiditySide::Taker,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
            Some(Money::new(0.0, Currency::USD())),
            None,
            None,
        );
        order = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(filled))
            .unwrap();
    }
    order
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_qty_at_filled_emits_modify_denied() {
    // Modify command with `target_total <= filled` must be rejected without
    // dispatching any trading action. A regression that drops the guard would amend a
    // venue order to `quantity = 0`, which the venue interprets as a cancel
    // and would race the legitimate modify path.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let voi = VenueOrderId::from("44444");
    let order = open_limit_order_with_filled_qty(
        &cache,
        "O-MOD-AT-FILLED",
        voi.as_str(),
        Quantity::from("0.0001"),
    );

    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(voi),
        Some(Quantity::from("0.0001")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.modify_order(cmd).unwrap();

    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await;
    assert_eq!(events.len(), 1, "expected one OrderModifyDenied");
    assert_eq!(events[0].0, order.client_order_id());
    assert!(
        events[0].1.contains("not greater than filled"),
        "reason: {}",
        events[0].1,
    );

    assert_eq!(*exchange_count.lock().await, 0);
    assert!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id())
            .is_none(),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_subtracts_filled_from_target_total() {
    // Modify on a partially filled order must send `target_total - filled` to
    // the venue. A regression that skips the subtraction would re-open the
    // entire target quantity and double-count the already-filled portion.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let voi = VenueOrderId::from("55001");
    // Order quantity is 0.0001; partially fill 0.00006 so 0.00004 remains
    // open. With target_total = 0.00009, modify should send 0.00003.
    let order = open_limit_order_with_filled_qty(
        &cache,
        "O-MOD-SUBTRACT",
        voi.as_str(),
        Quantity::from("0.00006"),
    );

    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(voi),
        Some(Quantity::from("0.00009")),
        Some(Price::from("56800.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.modify_order(cmd).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("modify action should have been sent");
    assert_eq!(action.get("type").and_then(|t| t.as_str()), Some("modify"));
    let size_str = action["order"]["s"]
        .as_str()
        .expect("size field on modify action");
    let size: f64 = size_str.parse().unwrap();
    assert!(
        (size - 0.00003).abs() < 1e-9,
        "modify size must be target_total - filled = 0.00003; got {size_str}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_per_order_inner_error_rejects_only_failing() {
    // Two-order list where the venue returns one status per order: the first
    // is a success and the second carries an inline `error`. The execution
    // client must emit OrderRejected for the failing entry only and leave
    // the successful order's context in place.
    let state = TestServerState::default();
    *state.order_response_override.lock().await = Some(json!({
        "status": "ok",
        "response": {
            "type": "order",
            "data": {
                "statuses": [
                    {"resting": {"oid": 70001_u64}},
                    {"error": "Order rejected: insufficient margin"},
                ]
            }
        }
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let cid_a = ClientOrderId::new("O-LIST-A");
    let cid_b = ClientOrderId::new("O-LIST-B");

    let order_a = make_limit_order(cid_a.as_str());
    let order_b = make_limit_order(cid_b.as_str());
    let init_a = order_a.init_event().clone();
    let init_b = order_b.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order_a.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order_b.clone(), None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("test-list-1"),
        instrument_id,
        strategy_id,
        vec![cid_a, cid_b],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init_a, init_b],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    let rejected = drain_rejected_events(&client, &mut rx).await;
    assert_eq!(
        rejected.len(),
        1,
        "only the failing order should be rejected"
    );
    assert_eq!(rejected[0].0, cid_b);
    assert!(
        rejected[0].1.contains("insufficient margin"),
        "reason: {}",
        rejected[0].1,
    );

    // Successful leg keeps its context; failed leg is cleaned up.
    assert!(
        client.ws_dispatch_state().lookup_context(&cid_a).is_some(),
        "successful order context must remain",
    );
    assert!(
        client.ws_dispatch_state().lookup_context(&cid_b).is_none(),
        "failed order context must be cleaned up",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_single_inner_error_rejects_entire_batch() {
    let state = TestServerState::default();
    state.inner_order_error_next.store(true, Ordering::Relaxed);
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let cid_a = ClientOrderId::new("O-BATCH-A");
    let cid_b = ClientOrderId::new("O-BATCH-B");
    let order_a = make_limit_order(cid_a.as_str());
    let order_b = make_limit_order(cid_b.as_str());

    for order in [&order_a, &order_b] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("test-list-single-error"),
        instrument_id,
        strategy_id,
        vec![cid_a, cid_b],
        UnixNanos::default(),
    );
    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![order_a.init_event().clone(), order_b.init_event().clone()],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order_list(cmd).unwrap();

    let rejected = drain_rejected_events(&client, &mut rx).await;
    let rejected_ids = rejected
        .iter()
        .map(|(cid, _)| *cid)
        .collect::<AHashSet<_>>();

    assert_eq!(rejected_ids, AHashSet::from([cid_a, cid_b]));
    assert!(
        rejected
            .iter()
            .all(|(_, reason)| reason == "Order rejected: insufficient margin")
    );
    assert!(client.ws_dispatch_state().lookup_context(&cid_a).is_none());
    assert!(client.ws_dispatch_state().lookup_context(&cid_b).is_none());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_normal_tpsl_stages_children_until_parent_fill() {
    // OrderFactory returns brackets as entry, SL, TP. Hyperliquid rejects a
    // plain reduce-only limit TP while a passive entry is still resting, so
    // only the parent may reach the venue before the first fill.
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let (cmd, cid_p, cid_tp, cid_sl) = add_normal_tpsl_bracket(&cache);

    client.submit_order_list(cmd).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("order action should have been sent");
    let wire_orders = action["orders"].as_array().expect("order action array");

    assert_eq!(action["grouping"], "na");
    assert_eq!(wire_orders.len(), 1);
    assert_eq!(
        wire_orders[0]["c"],
        Cloid::from_client_order_id(cid_p).to_hex()
    );
    assert!(client.ws_dispatch_state().lookup_context(&cid_p).is_some());
    assert!(client.ws_dispatch_state().lookup_context(&cid_tp).is_none());
    assert!(client.ws_dispatch_state().lookup_context(&cid_sl).is_none());

    client.disconnect().await.unwrap();
}

// Entry with OUO take-profit and stop-loss children, listed as OrderFactory returns them
fn add_normal_tpsl_bracket(
    cache: &Rc<RefCell<Cache>>,
) -> (SubmitOrderList, ClientOrderId, ClientOrderId, ClientOrderId) {
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from("ETH-USD-PERP.HYPERLIQUID");
    let cid_p = ClientOrderId::new("O-GRP-P");
    let cid_tp = ClientOrderId::new("O-GRP-TP");
    let cid_sl = ClientOrderId::new("O-GRP-SL");

    let parent = OrderAny::Limit(LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_p,
        OrderSide::Buy,
        Quantity::from(1),
        Price::from("3000.00"),
        TimeInForce::Gtc,
        None,
        false,
        false,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Oto),
        None,
        Some(vec![cid_tp, cid_sl]),
        None,
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));
    let take_profit = OrderAny::Limit(LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_tp,
        OrderSide::Sell,
        Quantity::from(1),
        Price::from("3200.00"),
        TimeInForce::Gtc,
        None,
        false,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_sl]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));
    let stop_loss = OrderAny::StopMarket(StopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_sl,
        OrderSide::Sell,
        Quantity::from(1),
        Price::from("2800.00"),
        TriggerType::LastPrice,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_tp]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));

    let init_p = parent.init_event().clone();
    let init_tp = take_profit.init_event().clone();
    let init_sl = stop_loss.init_event().clone();

    cache
        .borrow_mut()
        .add_order(parent, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(take_profit, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(stop_loss, None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("bracket-1"),
        instrument_id,
        strategy_id,
        vec![cid_p, cid_sl, cid_tp],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init_p, init_sl, init_tp],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    (cmd, cid_p, cid_tp, cid_sl)
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_market_parent_derives_price_from_quote() {
    // Guards the zero-placeholder regression: the venue rejects "p": "0" as
    // "Order has invalid price". Ask 104567.3 with 50 bps derives exactly
    // 105090 for BTC-USD-PERP (price_decimals=1, parse.rs vector).
    let state = TestServerState::default();
    let last_action = state.last_exchange_action.clone();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let cid_p = ClientOrderId::new("O-MKT-GRP-P");
    let cid_tp = ClientOrderId::new("O-MKT-GRP-TP");
    let cid_sl = ClientOrderId::new("O-MKT-GRP-SL");

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("104500.0"),
        Price::from("104567.3"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    cache.borrow_mut().add_quote(quote).unwrap();

    let parent = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_p,
        OrderSide::Buy,
        Quantity::from("0.0001"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
        false,
        false,
        Some(ContingencyType::Oto),
        None,
        Some(vec![cid_tp, cid_sl]),
        None,
        None,
        None,
        None,
        None,
    ));
    let take_profit = OrderAny::Limit(LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_tp,
        OrderSide::Sell,
        Quantity::from("0.0001"),
        Price::from("110000.00"),
        TimeInForce::Gtc,
        None,
        false,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_sl]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));
    let stop_loss = OrderAny::StopMarket(StopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_sl,
        OrderSide::Sell,
        Quantity::from("0.0001"),
        Price::from("100000.00"),
        TriggerType::LastPrice,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_tp]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));

    let init_p = parent.init_event().clone();
    let init_tp = take_profit.init_event().clone();
    let init_sl = stop_loss.init_event().clone();

    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(take_profit.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(stop_loss.clone(), None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("bracket-market-1"),
        instrument_id,
        strategy_id,
        vec![cid_p, cid_sl, cid_tp],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init_p, init_sl, init_tp],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let action = last_action
        .lock()
        .await
        .clone()
        .expect("order action should have been sent");
    let wire_orders = action["orders"].as_array().expect("order action array");

    assert_eq!(action["grouping"], "na");
    assert_eq!(wire_orders.len(), 1);
    assert_eq!(
        wire_orders[0]["c"],
        Cloid::from_client_order_id(cid_p).to_hex()
    );
    assert_eq!(wire_orders[0]["p"], "105090");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_market_no_quote_emits_denied() {
    // Without a cached quote the list path must deny like the single-order
    // path rather than send a zero price to the venue.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let cid = ClientOrderId::new("O-MKT-LIST-NO-QUOTE");

    let order = make_market_order(cid.as_str());
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("market-no-quote-list"),
        instrument_id,
        strategy_id,
        vec![cid],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].0, cid);
    assert_eq!(
        denied[0].1,
        "MARKET_PRICE_UNAVAILABLE: order_type=MARKET, instrument_id=BTC-USD-PERP.HYPERLIQUID"
    );
    assert_eq!(
        *exchange_count.lock().await,
        0,
        "no trading action should reach the venue",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_market_bracket_no_quote_denies_children() {
    // When a bracket's entry cannot be priced, its children must be denied
    // too: submitted alone they would rest at the venue as orphan exits
    // attached to no position.
    let state = TestServerState::default();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let cid_p = ClientOrderId::new("O-MKT-NQ-P");
    let cid_tp = ClientOrderId::new("O-MKT-NQ-TP");
    let cid_sl = ClientOrderId::new("O-MKT-NQ-SL");

    let parent = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_p,
        OrderSide::Buy,
        Quantity::from("0.0001"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
        false,
        false,
        Some(ContingencyType::Oto),
        None,
        Some(vec![cid_tp, cid_sl]),
        None,
        None,
        None,
        None,
        None,
    ));
    let take_profit = OrderAny::Limit(LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_tp,
        OrderSide::Sell,
        Quantity::from("0.0001"),
        Price::from("110000.00"),
        TimeInForce::Gtc,
        None,
        false,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_sl]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));
    let stop_loss = OrderAny::StopMarket(StopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_sl,
        OrderSide::Sell,
        Quantity::from("0.0001"),
        Price::from("100000.00"),
        TriggerType::LastPrice,
        TimeInForce::Gtc,
        None,
        true,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_tp]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));

    let init_p = parent.init_event().clone();
    let init_tp = take_profit.init_event().clone();
    let init_sl = stop_loss.init_event().clone();

    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(take_profit.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(stop_loss.clone(), None, None, false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("bracket-no-quote-1"),
        instrument_id,
        strategy_id,
        vec![cid_p, cid_sl, cid_tp],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        strategy_id,
        order_list,
        vec![init_p, init_sl, init_tp],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    let denied = drain_denied_events(&client, &mut rx).await;
    assert_eq!(denied.len(), 3);
    assert_eq!(denied[0].0, cid_p);
    assert_eq!(
        denied[0].1,
        "MARKET_PRICE_UNAVAILABLE: order_type=MARKET, instrument_id=BTC-USD-PERP.HYPERLIQUID"
    );
    assert_eq!(denied[1].0, cid_sl);
    assert_eq!(denied[1].1, "ORDER_LIST_DENIED: bracket-no-quote-1");
    assert_eq!(denied[2].0, cid_tp);
    assert_eq!(denied[2].1, "ORDER_LIST_DENIED: bracket-no-quote-1");
    assert_eq!(
        *exchange_count.lock().await,
        0,
        "no trading action should reach the venue",
    );
    assert!(client.ws_dispatch_state().lookup_context(&cid_p).is_none());
    assert!(client.ws_dispatch_state().lookup_context(&cid_tp).is_none());
    assert!(client.ws_dispatch_state().lookup_context(&cid_sl).is_none());

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::quote_size(false, 25, None, Some("108900"), "891.6", true)]
#[case::same_client(false, 25, None, Some("108900"), "891.6", false)]
#[case::take_profit_at_venue(false, 10_000, None, None, "891.6", false)]
#[case::protected_stop(true, 25, Some("888.8"), Some("109725"), "888.8", false)]
#[case::cached_orders(true, 25, None, Some("109725"), "898.4", false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_connect_restores_held_trigger_market_prices(
    #[case] restart: bool,
    #[case] market_order_slippage_bps: u32,
    #[case] protection_price: Option<&str>,
    #[case] take_profit_price: Option<&str>,
    #[case] stop_loss_price: &str,
    #[case] quote_size: bool,
) {
    let _capture_guard = capture_execution_warnings().await;
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let config = HyperliquidExecutionClientConfig {
        market_order_slippage_bps,
        ..create_test_exec_config(addr)
    };

    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    client.start().unwrap();

    if !restart {
        client.connect().await.unwrap();
    }

    let mut factory = OrderFactory::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        None,
        None,
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        true,
    );

    let mut orders = factory
        .bracket()
        .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .order_side(OrderSide::Buy)
        .quantity(Quantity::from("0.0001"))
        .entry_client_order_id(ClientOrderId::from("O-HELD-P"))
        .entry_order_type(OrderType::Limit)
        .entry_price(Price::from("100000.0"))
        .tp_client_order_id(ClientOrderId::from("O-HELD-PRICE-TP"))
        .tp_order_type(OrderType::MarketIfTouched)
        .tp_trigger_price(Price::from("110000.0"))
        .tp_post_only(false)
        .sl_client_order_id(ClientOrderId::from("O-HELD-PRICE-SL"))
        .sl_trigger_price(Price::from("900.7"))
        .call();

    if let Some(price) = protection_price {
        let OrderAny::StopMarket(stop) = &mut orders[1] else {
            panic!("Expected a stop-market exit");
        };

        stop.protection_price = Some(Price::from(price));
    }

    if quote_size {
        add_test_quote_to_cache(&cache, "100000.0", "100001.0");
        let mut stop = orders[1].init_event().clone();
        stop.quantity = Quantity::from("10");
        stop.quote_quantity = true;
        orders[1] = OrderAny::from_events(vec![OrderEventAny::Initialized(stop)]).unwrap();
    }

    let list_id = orders[0].order_list_id().unwrap();
    let params = make_slippage_params(json!(100));
    let cmd = make_submit_list_cmd(list_id.as_str(), &orders, Some(params));
    add_orders_to_cache(&cache, &orders);
    cache
        .borrow_mut()
        .add_order_list(cmd.order_list.clone())
        .unwrap();

    if !restart {
        client.submit_order_list(cmd).unwrap();
        let events = collect_order_events_after_tasks(&client, &mut rx).await;
        assert_eq!(
            sent_order_cloids(&state).await,
            [held_bracket_cloid("P")],
            "{events:?}"
        );
        client.disconnect().await.unwrap();
    }

    accept_order_in_cache(&cache, orders[0].clone(), VenueOrderId::from("12345"));

    if take_profit_price.is_none() {
        add_held_child_status(&state, "PRICE-TP", "open").await;
    } else if !restart {
        client.connect().await.unwrap();
        client.disconnect().await.unwrap();
    }

    if quote_size {
        state.pause_next_order_status.store(true, Ordering::Release);

        let change_quote = async {
            tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
                .await
                .unwrap();
            add_test_quote_to_cache(&cache, "0.0", "100001.0");
            state.info_release.notify_one();
        };

        let (connected, ()) = tokio::join!(client.connect(), change_quote);
        connected.unwrap();
    } else {
        client.connect().await.unwrap();
    }

    let before_fill = *state.exchange_request_count.lock().await;
    let submitted = drain_submitted_ids(&mut rx);
    let warnings = EXECUTION_WARNINGS.0.lock().clone();
    *state.last_exchange_action.lock().await = None;

    send_held_order_fill(&state, "P", 12345, "0.0001");
    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    let action = state.last_exchange_action.lock().await.clone().unwrap();
    let exits = action["orders"].as_array().unwrap();
    let stop = exits.last().unwrap();
    assert_eq!(before_fill, usize::from(!restart));
    assert_eq!(*state.exchange_request_count.lock().await, before_fill + 1);
    assert_eq!(stop["c"], held_bracket_cloid("PRICE-SL"));
    assert_eq!(stop["p"], stop_loss_price);
    assert_eq!(stop["s"], "0.0001");

    if let Some(price) = take_profit_price {
        assert!(submitted.is_empty());
        assert_eq!(exits.len(), 2);
        assert_eq!(exits[0]["c"], held_bracket_cloid("PRICE-TP"));
        assert_eq!(exits[0]["p"], price);
    } else {
        assert_eq!(submitted, [ClientOrderId::from("O-HELD-PRICE-TP")]);
        assert_eq!(exits.len(), 1);
    }

    for child in ["TP", "SL"] {
        let message = format!(
            "Restoring bracket child O-HELD-PRICE-{child} with configured slippage of \
             {market_order_slippage_bps} bps, no matching staged price"
        );
        let expect_fallback = restart && (child == "TP" || protection_price.is_none());
        assert_eq!(warnings.contains(&message), expect_fallback, "{warnings:?}");
    }
}

#[rstest]
#[case::filled_entry_none_at_venue(true, &[], &["TP", "SL"])]
#[case::filled_entry_stop_at_venue(true, &["SL"], &["TP"])]
#[case::filled_entry_both_at_venue(true, &["TP", "SL"], &[])]
#[case::open_entry_both_at_venue(false, &["TP", "SL"], &[])]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_sends_only_held_children_unknown_to_venue(
    #[case] parent_filled: bool,
    #[case] at_venue: &[&str],
    #[case] expected_sent: &[&str],
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    let parent_status = if parent_filled {
        OrderStatus::Filled
    } else {
        OrderStatus::Accepted
    };

    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", parent_status);
    client.start().unwrap();

    for child in at_venue {
        add_held_child_status(&state, child, "open").await;
    }

    client.connect().await.unwrap();

    if !parent_filled {
        send_held_order_fill(&state, "P", 900, "0.0001");
    }

    let mut submitted = AHashSet::new();
    let mut parent_fill_seen = parent_filled;
    tokio::time::timeout(Duration::from_secs(15), async {
        while submitted.len() < 2 || !parent_fill_seen {
            match rx.recv().await.unwrap() {
                ExecutionEvent::Order(OrderEventAny::Submitted(event)) => {
                    assert!(submitted.insert(event.client_order_id));
                }
                ExecutionEvent::Order(OrderEventAny::Filled(_)) => parent_fill_seen = true,
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    if !expected_sent.is_empty() {
        wait_until_async(
            || async { state.last_exchange_action.lock().await.is_some() },
            Duration::from_secs(5),
        )
        .await;
    }

    let sent = sent_order_cloids(&state).await;

    let marker = make_limit_order("O-HELD-MARKER");
    let marker_cloid = held_bracket_cloid("MARKER");
    cache
        .borrow_mut()
        .add_order(marker.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&marker)).unwrap();
    wait_until_async(
        || async { sent_order_cloids(&state).await == [marker_cloid.as_str()] },
        Duration::from_secs(5),
    )
    .await;
    let request_count = *state.exchange_request_count.lock().await;

    // Disconnect drains the session tasks, so an unexpected child batch emits its events by now
    client.disconnect().await.unwrap();
    let late_submitted_ids = drain_submitted_ids(&mut rx);

    let expected = expected_sent
        .iter()
        .map(|child| held_bracket_cloid(child))
        .collect::<Vec<_>>();
    assert_eq!(sent, expected);
    assert_eq!(request_count, usize::from(!expected.is_empty()) + 1);
    assert_eq!(late_submitted_ids, [ClientOrderId::from("O-HELD-MARKER")]);
    assert_eq!(
        submitted,
        AHashSet::from([
            ClientOrderId::from("O-HELD-TP"),
            ClientOrderId::from("O-HELD-SL"),
        ])
    );
}

#[rstest]
#[case::expiring_stop(TimeInForce::Gtd, false, None, 50, "UNSUPPORTED_TIME_IN_FORCE: GTD")]
#[case::unpriced_stop(TimeInForce::Gtc, false, None, 10_000, SLIPPAGE_PRICE_REASON)]
#[case::post_only_stop_limit(TimeInForce::Gtc, true, None, 50, "UNSUPPORTED_POST_ONLY")]
#[case::display_qty_stop_limit(
    TimeInForce::Gtc,
    false,
    Some(Quantity::from("0.00005")),
    50,
    UNSUPPORTED_DISPLAY_QTY_REASON
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_restores_bracket_with_unsupported_stop(
    #[case] stop_loss_time_in_force: TimeInForce,
    #[case] stop_loss_post_only: bool,
    #[case] stop_loss_display_qty: Option<Quantity>,
    #[case] market_order_slippage_bps: u32,
    #[case] stop_reason: &str,
    #[values(false, true)] at_venue: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let config = HyperliquidExecutionClientConfig {
        market_order_slippage_bps,
        ..create_test_exec_config(addr)
    };

    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    let bracket = HeldBracket {
        stop_loss_time_in_force,
        stop_loss_post_only,
        stop_loss_display_qty,
        ..Default::default()
    };

    add_bracket_to_cache(&cache, &bracket);

    if at_venue {
        add_held_child_status(&state, "SL", "open").await;
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;
    let sent = sent_order_cloids(&state).await;
    let stop_loss_id = ClientOrderId::from("O-HELD-SL");
    let is_stop_tracked = client
        .ws_dispatch_state()
        .lookup_context(&stop_loss_id)
        .is_some();

    client.disconnect().await.unwrap();
    let request_count = *state.exchange_request_count.lock().await;
    let events = drain_order_events(&mut rx);
    for event in &events {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let take_profit_id = ClientOrderId::from("O-HELD-TP");
    let statuses =
        [take_profit_id, stop_loss_id].map(|id| cache.borrow().order(&id).unwrap().status());

    let (expected_reasons, expected_stop_status) = if at_venue {
        (Vec::new(), OrderStatus::Submitted)
    } else {
        (
            vec![(stop_loss_id.to_string(), stop_reason.to_string())],
            OrderStatus::Denied,
        )
    };

    let denied = events
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Denied(_)))
        .cloned()
        .collect::<Vec<_>>();

    assert_eq!(sent, [held_bracket_cloid("TP")]);
    assert_eq!(request_count, 1);
    assert_eq!(denied_reasons(&denied), expected_reasons);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(statuses, [OrderStatus::Submitted, expected_stop_status]);
    assert_eq!(is_stop_tracked, at_venue);
}

#[rstest]
#[case::entry_fills(true)]
#[case::stop_canceled(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_restored_unsupported_stop_with_resting_entry(#[case] entry_fills: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    let bracket = HeldBracket {
        parent_status: OrderStatus::Accepted,
        stop_loss_time_in_force: TimeInForce::Gtd,
        ..Default::default()
    };

    add_bracket_to_cache(&cache, &bracket);
    client.start().unwrap();
    client.connect().await.unwrap();
    let events_on_connect = drain_order_events(&mut rx);
    let stop_loss_id = ClientOrderId::from("O-HELD-SL");

    if entry_fills {
        send_held_order_fill(&state, "P", 777, "0.0001");
        wait_until_async(
            || async { state.last_exchange_action.lock().await.is_some() },
            Duration::from_secs(5),
        )
        .await;
    } else {
        client
            .cancel_order(CancelOrder::new(
                TraderId::from("TESTER-001"),
                Some(*HYPERLIQUID_CLIENT_ID),
                StrategyId::from("S-001"),
                InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT),
                stop_loss_id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None, // correlation_id
                None, // causation_id
            ))
            .unwrap();
    }

    client.disconnect().await.unwrap();
    let request_count = *state.exchange_request_count.lock().await;
    let events = drain_order_events(&mut rx)
        .into_iter()
        .filter(|event| event.client_order_id() != ClientOrderId::from("O-HELD-P"))
        .collect::<Vec<_>>();

    assert!(events_on_connect.is_empty(), "{events_on_connect:?}");
    assert_eq!(request_count, usize::from(entry_fills));

    if entry_fills {
        assert_eq!(sent_order_cloids(&state).await, [held_bracket_cloid("TP")]);
        assert_eq!(
            denied_reasons(&events[..1]),
            [(
                stop_loss_id.to_string(),
                "UNSUPPORTED_TIME_IN_FORCE: GTD".to_string()
            )]
        );
        assert!(
            matches!(
                &events[1..],
                [OrderEventAny::Submitted(submitted)]
                    if submitted.client_order_id == ClientOrderId::from("O-HELD-TP")
            ),
            "{events:?}"
        );
    } else {
        assert!(
            matches!(
                events.as_slice(),
                [OrderEventAny::Canceled(canceled)] if canceled.client_order_id == stop_loss_id
            ),
            "{events:?}"
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_cancels_unsupported_stop_when_sibling_closed_at_venue() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    let bracket = HeldBracket {
        stop_loss_time_in_force: TimeInForce::Gtd,
        ..Default::default()
    };

    add_bracket_to_cache(&cache, &bracket);
    add_held_child_status(&state, "TP", "filled").await;
    client.start().unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let events = drain_order_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [
                OrderEventAny::Submitted(submitted),
                OrderEventAny::Canceled(canceled),
            ] if submitted.client_order_id == ClientOrderId::from("O-HELD-TP")
                && canceled.client_order_id == ClientOrderId::from("O-HELD-SL")
        ),
        "{events:?}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_retries_held_children_after_failed_venue_lookup() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    client.start().unwrap();

    // The adapter looks up the take-profit first, so the failure follows a known child
    add_held_child_status(&state, "TP", "open").await;
    let stop_loss_cloid = held_bracket_cloid("SL");
    state
        .order_status_cloid_responses
        .lock()
        .await
        .insert(stop_loss_cloid.clone(), json!({"status": "invalid"}));

    let error = client.connect().await.unwrap_err();
    let sent_after_failure = *state.exchange_request_count.lock().await;
    let events_after_failure = drain_order_events(&mut rx);
    state
        .order_status_cloid_responses
        .lock()
        .await
        .remove(&stop_loss_cloid);
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    let submitted_ids = drain_order_events(&mut rx)
        .iter()
        .map(|event| match event {
            OrderEventAny::Submitted(event) => event.client_order_id,
            event => panic!("Expected only submitted events, found {event:?}"),
        })
        .collect::<Vec<_>>();

    assert_eq!(
        error.to_string(),
        "failed to check bracket order O-HELD-SL at the venue"
    );
    assert_eq!(sent_after_failure, 0);
    assert!(events_after_failure.is_empty());
    assert_eq!(
        submitted_ids,
        [
            ClientOrderId::from("O-HELD-TP"),
            ClientOrderId::from("O-HELD-SL"),
        ]
    );
    assert_eq!(sent_order_cloids(&state).await, [stop_loss_cloid]);
    assert_eq!(*state.exchange_request_count.lock().await, 1);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_sends_held_children_after_failed_stream_setup() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    client.start().unwrap();

    state.reject_ws_connections.store(true, Ordering::Relaxed);
    client.connect().await.unwrap_err();
    let sent_after_failure = *state.exchange_request_count.lock().await;
    state.reject_ws_connections.store(false, Ordering::Relaxed);
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    assert_eq!(sent_after_failure, 0);
    assert_eq!(
        sent_order_cloids(&state).await,
        [held_bracket_cloid("TP"), held_bracket_cloid("SL")]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 1);
}

#[rstest]
#[case::accepted_then_filled(OrderStatus::Accepted, "0", &["TP", "SL"])]
#[case::submitted_then_filled(OrderStatus::Submitted, "0", &["TP", "SL"])]
#[case::accepted_resting(OrderStatus::Accepted, "0.0001", &[])]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_sends_held_children_when_entry_filled_offline(
    #[case] cached_status: OrderStatus,
    #[case] remaining_size: &str,
    #[case] expected_sent: &[&str],
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", cached_status);
    let filled = remaining_size == "0";
    let cloid = held_bracket_cloid("P");
    let mut entry = historical_order("BTC", 900);
    entry["order"]["cloid"] = json!(cloid);
    entry["order"]["origSz"] = json!("0.0001");
    entry["order"]["sz"] = json!(remaining_size);
    entry["status"] = json!(if filled { "filled" } else { "open" });
    state
        .order_status_cloid_responses
        .lock()
        .await
        .insert(cloid, json!({"status": "order", "order": entry}));
    client.start().unwrap();

    client.connect().await.unwrap();

    if filled {
        wait_until_async(
            || async { state.last_exchange_action.lock().await.is_some() },
            Duration::from_secs(5),
        )
        .await;
    }

    let sent = sent_order_cloids(&state).await;

    let marker = make_limit_order("O-HELD-MARKER");
    cache
        .borrow_mut()
        .add_order(marker.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&marker)).unwrap();
    wait_until_async(
        || async { sent_order_cloids(&state).await == [held_bracket_cloid("MARKER")] },
        Duration::from_secs(5),
    )
    .await;
    let request_count = *state.exchange_request_count.lock().await;

    // Disconnect drains the session tasks, so an unexpected child batch emits its events by now
    client.disconnect().await.unwrap();
    let submitted_ids = drain_submitted_ids(&mut rx);

    let expected = expected_sent
        .iter()
        .map(|child| held_bracket_cloid(child))
        .collect::<Vec<_>>();
    assert_eq!(sent, expected);
    assert_eq!(request_count, usize::from(filled) + 1);
    let expected_submitted = expected_sent
        .iter()
        .chain(&["MARKER"])
        .map(|child| ClientOrderId::from(format!("O-HELD-{child}")))
        .collect::<Vec<_>>();
    assert_eq!(submitted_ids, expected_submitted);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_restored_venue_child_resizes_when_sent_sibling_partially_fills() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    add_held_child_status(&state, "SL", "open").await;
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;

    send_held_order_fill(&state, "TP", 777, "0.00005");
    wait_until_async(
        || async { *state.exchange_request_count.lock().await == 2 },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    let action = state.last_exchange_action.lock().await.clone().unwrap();
    assert_eq!(action["type"], "modify");
    assert_eq!(action["oid"], held_bracket_cloid("SL"));
    assert_eq!(action["order"]["s"], "0.00005");
}

#[rstest]
#[case::already_at_venue(true)]
#[case::sent_on_connect(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_startup_mass_status_matches_restored_children(#[case] already_at_venue: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);

    if already_at_venue {
        add_held_child_status(&state, "TP", "open").await;
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;

    *state.frontend_open_orders_response.lock().await =
        Some(json!([held_take_profit_open_order(901)]));
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();

    for event in drain_order_events(&mut rx) {
        cache.borrow_mut().update_order(&event).unwrap();
    }

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    let result = manager.reconcile_execution_mass_status(&mass, &engine);

    let take_profit_id = ClientOrderId::from("O-HELD-TP");
    let venue_order_id = VenueOrderId::from("901");
    assert_eq!(
        mass.order_reports()[&venue_order_id].client_order_id,
        Some(take_profit_id)
    );
    assert!(result.external_orders.is_empty());
    let cache = cache.borrow();
    let take_profit = cache.order(&take_profit_id).unwrap();
    assert_eq!(take_profit.status(), OrderStatus::Accepted);
    assert_eq!(take_profit.venue_order_id(), Some(venue_order_id));
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 3);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_startup_mass_status_matches_child_closed_during_collection() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    add_held_child_status(&state, "TP", "open").await;
    client.start().unwrap();
    client.connect().await.unwrap();

    // The stream closes the child mid-collection, while the venue snapshot still reports it as open
    let open_order = held_take_profit_open_order(901);
    let update = json!({
        "order": open_order,
        "status": "canceled",
        "statusTimestamp": 1_700_000_000_002_u64,
    });
    *state.frontend_open_orders_response.lock().await =
        Some(json!([open_order, held_take_profit_open_order(902)]));
    let take_profit_id = ClientOrderId::from("O-HELD-TP");
    state.pause_next_info.store(true, Ordering::Release);

    let close_child = async {
        state.info_started.notified().await;
        state
            .stream_frames
            .send(order_updates_frame(&[update]))
            .unwrap();
        recv_order_events_until(
            &mut rx,
            |event| matches!(event, OrderEventAny::Canceled(event) if event.client_order_id == take_profit_id),
        )
        .await;
        state.info_release.notify_one();
    };

    let (mass, ()) = tokio::join!(client.generate_mass_status(None), close_child);
    let mass = mass.unwrap().unwrap();
    client.disconnect().await.unwrap();

    let reports = mass.order_reports();
    assert_eq!(
        reports[&VenueOrderId::from("901")].client_order_id,
        Some(take_profit_id)
    );
    assert_eq!(
        reports[&VenueOrderId::from("902")].client_order_id,
        Some(ClientOrderId::from(held_bracket_cloid("TP")))
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_startup_mass_status_matches_child_sent_during_collection() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Accepted);
    client.start().unwrap();
    client.connect().await.unwrap();

    *state.frontend_open_orders_response.lock().await =
        Some(json!([held_take_profit_open_order(901)]));
    state.pause_next_info.store(true, Ordering::Release);

    let fill_entry = async {
        state.info_started.notified().await;
        send_held_order_fill(&state, "P", 900, "0.0001");
        wait_until_async(
            || async { state.last_exchange_action.lock().await.is_some() },
            Duration::from_secs(5),
        )
        .await;
        state.info_release.notify_one();
    };

    let (mass, ()) = tokio::join!(client.generate_mass_status(None), fill_entry);
    let mass = mass.unwrap().unwrap();
    client.disconnect().await.unwrap();

    assert_eq!(
        mass.order_reports()[&VenueOrderId::from("901")].client_order_id,
        Some(ClientOrderId::from("O-HELD-TP"))
    );
}

#[rstest]
#[case::canceled_after_connect(OrderStatus::Filled, false)]
#[case::filled_after_entry_fill(OrderStatus::Accepted, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_startup_mass_status_matches_child_sent_and_closed_during_collection(
    #[case] entry_status: OrderStatus,
    #[case] child_filled: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", entry_status);
    client.start().unwrap();
    client.connect().await.unwrap();

    let open_order = held_take_profit_open_order(901);
    let canceled = json!({
        "order": open_order,
        "status": "canceled",
        "statusTimestamp": 1_700_000_000_002_u64,
    });
    *state.frontend_open_orders_response.lock().await = Some(json!([open_order]));
    let take_profit_id = ClientOrderId::from("O-HELD-TP");
    state.pause_next_info.store(true, Ordering::Release);

    let close_child = async {
        state.info_started.notified().await;

        if entry_status == OrderStatus::Accepted {
            send_held_order_fill(&state, "P", 900, "0.0001");
        }

        wait_until_async(
            || async { state.last_exchange_action.lock().await.is_some() },
            Duration::from_secs(5),
        )
        .await;

        if child_filled {
            send_held_order_fill(&state, "TP", 901, "0.0001");
        } else {
            state
                .stream_frames
                .send(order_updates_frame(&[canceled]))
                .unwrap();
        }

        recv_order_events_until(&mut rx, |event| {
            event.client_order_id() == take_profit_id
                && matches!(event, OrderEventAny::Filled(_) | OrderEventAny::Canceled(_))
        })
        .await;

        state.info_release.notify_one();
    };

    let (mass, ()) = tokio::join!(client.generate_mass_status(None), close_child);
    let mass = mass.unwrap().unwrap();
    client.disconnect().await.unwrap();

    assert_eq!(
        mass.order_reports()[&VenueOrderId::from("901")].client_order_id,
        Some(take_profit_id)
    );
}

#[rstest]
#[case::own_client(Some("HYPERLIQUID"), "HYPERLIQUID-001", "O-HELD-P")]
#[case::own_account_without_client(None, "HYPERLIQUID-001", "O-HELD-P")]
#[case::another_client(Some("HYPERLIQUID-B"), "HYPERLIQUID-001", &held_bracket_cloid("P"))]
#[case::another_account_without_client(None, "HYPERLIQUID-002", &held_bracket_cloid("P"))]
#[tokio::test(flavor = "multi_thread")]
async fn test_startup_mass_status_matches_only_orders_of_own_client(
    #[case] client_id: Option<&str>,
    #[case] account_id: &str,
    #[case] expected: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    let bracket = HeldBracket {
        account_id,
        client_id,
        parent_status: OrderStatus::Submitted,
        ..Default::default()
    };

    add_bracket_to_cache(&cache, &bracket);
    client.start().unwrap();
    client.connect().await.unwrap();

    let mut open_order = historical_order("BTC", 900)["order"].take();
    open_order["cloid"] = json!(held_bracket_cloid("P"));
    *state.frontend_open_orders_response.lock().await = Some(json!([open_order]));
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();

    assert_eq!(
        mass.order_reports()[&VenueOrderId::from("900")].client_order_id,
        Some(ClientOrderId::from(expected))
    );
}

#[rstest]
#[case::known_first([901, 902])]
#[case::known_last([902, 901])]
#[tokio::test(flavor = "multi_thread")]
async fn test_startup_mass_status_matches_only_known_order_for_repeated_cloid(
    #[case] open_oids: [u64; 2],
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    add_held_child_status(&state, "TP", "open").await;
    client.start().unwrap();
    client.connect().await.unwrap();
    *state.frontend_open_orders_response.lock().await =
        Some(json!(open_oids.map(held_take_profit_open_order)));
    *state.user_fills_response.lock().await = Some(json!(open_oids.map(|oid| {
        let mut fill = user_fill("BTC", oid);
        fill["side"] = json!("A");
        fill["sz"] = json!("0.00001");
        fill["cloid"] = json!(held_bracket_cloid("TP"));
        fill
    })));

    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();

    let order_reports = mass.order_reports();
    let fill_reports = mass.fill_reports();

    for (oid, expected) in [
        ("901", ClientOrderId::from("O-HELD-TP")),
        ("902", ClientOrderId::from(held_bracket_cloid("TP"))),
    ] {
        let venue_order_id = VenueOrderId::from(oid);
        let fill_ids: Vec<_> = fill_reports[&venue_order_id]
            .iter()
            .map(|report| report.client_order_id)
            .collect();
        assert_eq!(
            order_reports[&venue_order_id].client_order_id,
            Some(expected)
        );
        assert_eq!(fill_ids, [Some(expected)]);
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_restored_venue_child_fill_cancels_staged_sibling() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Accepted);
    add_held_child_status(&state, "SL", "open").await;
    client.start().unwrap();
    client.connect().await.unwrap();

    send_held_order_fill(&state, "SL", 901, "0.0001");
    send_held_order_fill(&state, "P", 900, "0.0001");
    let mut canceled_ids = Vec::new();
    let mut canceled_causations = Vec::new();
    let mut sl_fill_event_id = None;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await.unwrap() {
                ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                    canceled_ids.push(event.client_order_id);
                    canceled_causations.push(event.causation_id);
                }
                ExecutionEvent::Order(OrderEventAny::Filled(event))
                    if event.client_order_id == ClientOrderId::from("O-HELD-SL") =>
                {
                    sl_fill_event_id = Some(event.event_id);
                }
                ExecutionEvent::Order(OrderEventAny::Filled(event))
                    if event.client_order_id == ClientOrderId::from("O-HELD-P") =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    let marker = make_limit_order("O-HELD-MARKER");
    cache
        .borrow_mut()
        .add_order(marker.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&marker)).unwrap();
    wait_until_async(
        || async { sent_order_cloids(&state).await == [held_bracket_cloid("MARKER")] },
        Duration::from_secs(5),
    )
    .await;
    let request_count = *state.exchange_request_count.lock().await;

    // Disconnect drains the session tasks, so an unexpected child batch emits its events by now
    client.disconnect().await.unwrap();
    let late_submitted_ids = drain_submitted_ids(&mut rx);

    assert_eq!(canceled_ids, [ClientOrderId::from("O-HELD-TP")]);
    assert!(sl_fill_event_id.is_some());
    assert_eq!(
        canceled_causations,
        [sl_fill_event_id],
        "Restored child fill canceling staged sibling must propagate the parent fill event ID",
    );
    assert_eq!(request_count, 1);
    assert_eq!(late_submitted_ids, [ClientOrderId::from("O-HELD-MARKER")]);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_restored_venue_child_filled_marker_cancels_staged_sibling_with_none_causation() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Accepted);
    add_held_child_status(&state, "SL", "open").await;
    client.start().unwrap();
    client.connect().await.unwrap();

    let mut sl_marker = historical_order("BTC", 901);
    sl_marker["order"]["side"] = json!("A");
    sl_marker["order"]["origSz"] = json!("0.0001");
    sl_marker["order"]["sz"] = json!("0.0");
    sl_marker["order"]["cloid"] = json!(held_bracket_cloid("SL"));
    sl_marker["status"] = json!("filled");
    sl_marker["statusTimestamp"] = json!(get_atomic_clock_realtime().get_time_ns().as_millis());
    state
        .stream_frames
        .send(json!({"channel": "orderUpdates", "data": [sl_marker]}))
        .unwrap();

    let canceled = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let ExecutionEvent::Order(OrderEventAny::Canceled(event)) = rx.recv().await.unwrap()
            {
                break event;
            }
        }
    })
    .await
    .unwrap();

    client.disconnect().await.unwrap();

    assert_eq!(canceled.client_order_id, ClientOrderId::from("O-HELD-TP"));
    assert_eq!(
        canceled.causation_id, None,
        "Status-only Filled marker emits no OrderFilled so staged sibling cancel must leave causation None",
    );
}

#[rstest]
#[case::filled(true)]
#[case::canceled_at_venue(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_cancels_held_child_when_cached_sibling_closed(#[case] sibling_filled: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("HYPERLIQUID-001");
    add_test_account_to_cache(&cache, account_id);
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    let stop_loss_id = ClientOrderId::from("O-HELD-SL");
    let stop_loss = cache.borrow().order(&stop_loss_id).unwrap().clone();

    let submitted = OrderSubmitted::new(
        stop_loss.trader_id(),
        stop_loss.strategy_id(),
        stop_loss.instrument_id(),
        stop_loss_id,
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let accepted = OrderAccepted::new(
        stop_loss.trader_id(),
        stop_loss.strategy_id(),
        stop_loss.instrument_id(),
        stop_loss_id,
        VenueOrderId::from("901"),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    );

    let closed = if sibling_filled {
        OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(stop_loss.trader_id())
                .strategy_id(stop_loss.strategy_id())
                .instrument_id(stop_loss.instrument_id())
                .client_order_id(stop_loss_id)
                .venue_order_id(VenueOrderId::from("901"))
                .account_id(account_id)
                .order_side(OrderSide::Sell)
                .last_qty(stop_loss.quantity())
                .last_px(Price::from("90000.0"))
                .build(),
        )
    } else {
        OrderEventAny::Canceled(
            OrderCanceledSpec::builder()
                .trader_id(stop_loss.trader_id())
                .strategy_id(stop_loss.strategy_id())
                .instrument_id(stop_loss.instrument_id())
                .client_order_id(stop_loss_id)
                .venue_order_id(VenueOrderId::from("901"))
                .account_id(account_id)
                .build(),
        )
    };

    for event in [
        OrderEventAny::Submitted(submitted),
        OrderEventAny::Accepted(accepted),
        closed,
    ] {
        cache.borrow_mut().update_order(&event).unwrap();
    }

    client.start().unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let events = drain_order_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [OrderEventAny::Canceled(canceled)]
                if canceled.client_order_id == ClientOrderId::from("O-HELD-TP")
        ),
        "{events:?}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[case::filled_entry(OrderStatus::Filled)]
#[case::unfilled_entry_lookup_fails(OrderStatus::Accepted)]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_cancels_held_child_when_sibling_closed_at_venue(
    #[case] cached_status: OrderStatus,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", cached_status);
    add_held_child_status(&state, "SL", "filled").await;
    state
        .order_status_cloid_responses
        .lock()
        .await
        .insert(held_bracket_cloid("P"), json!({"status": "invalid"}));
    client.start().unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let events = drain_order_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [
                OrderEventAny::Submitted(submitted),
                OrderEventAny::Canceled(canceled),
            ] if submitted.client_order_id == ClientOrderId::from("O-HELD-SL")
                && canceled.client_order_id == ClientOrderId::from("O-HELD-TP")
        ),
        "{events:?}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_cancels_held_child_when_submitted_sibling_closed_at_venue() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    let stop_loss_id = ClientOrderId::from("O-HELD-SL");
    let stop_loss = cache.borrow().order(&stop_loss_id).unwrap().clone();

    let submitted = OrderSubmitted::new(
        stop_loss.trader_id(),
        stop_loss.strategy_id(),
        stop_loss.instrument_id(),
        stop_loss_id,
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();
    add_held_child_status(&state, "SL", "filled").await;
    client.start().unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let events = drain_order_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [OrderEventAny::Canceled(canceled)]
                if canceled.client_order_id == ClientOrderId::from("O-HELD-TP")
        ),
        "{events:?}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_keeps_staged_brackets_when_later_venue_lookup_fails() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    for name in ["A", "B"] {
        let bracket = HeldBracket {
            name,
            parent_status: OrderStatus::Submitted,
            ..Default::default()
        };

        add_bracket_to_cache(&cache, &bracket);
    }

    // The adapter looks up the brackets in the order the cache lists them
    let parent_ids: Vec<_> = cache
        .borrow()
        .order_lists(None, None, None, None)
        .iter()
        .map(|order_list| order_list.client_order_ids[0])
        .collect();
    let cloids: Vec<_> = parent_ids
        .iter()
        .map(|parent_id| Cloid::from_client_order_id(*parent_id).to_hex())
        .collect();
    client.start().unwrap();
    state.reject_ws_connections.store(true, Ordering::Relaxed);
    client.connect().await.unwrap_err();
    state.reject_ws_connections.store(false, Ordering::Relaxed);

    let mut entry = historical_order("BTC", 900);
    entry["order"]["cloid"] = json!(cloids[0]);
    entry["order"]["origSz"] = json!("0.0001");
    entry["order"]["sz"] = json!("0.0001");
    entry["status"] = json!("canceled");
    state.order_status_cloid_responses.lock().await.extend([
        (
            cloids[0].clone(),
            json!({"status": "order", "order": entry}),
        ),
        (cloids[1].clone(), json!({"status": "invalid"})),
    ]);

    let error = client.connect().await.unwrap_err();
    let events_after_failure = drain_order_events(&mut rx);
    state
        .order_status_cloid_responses
        .lock()
        .await
        .remove(&cloids[1]);
    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let canceled_parent_ids: Vec<_> = drain_order_events(&mut rx)
        .iter()
        .map(|event| match event {
            OrderEventAny::Canceled(event) => {
                let cache = cache.borrow();
                let order = cache.order(&event.client_order_id).unwrap();
                order.parent_order_id().unwrap()
            }
            event => panic!("Expected only canceled events, found {event:?}"),
        })
        .collect();

    assert_eq!(
        error.to_string(),
        format!(
            "failed to check bracket order {} at the venue",
            parent_ids[1]
        )
    );
    assert!(events_after_failure.is_empty(), "{events_after_failure:?}");
    assert_eq!(canceled_parent_ids, [parent_ids[0], parent_ids[0]]);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_sends_held_children_when_entry_open_after_position_closed() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::PartiallyFilled);
    add_held_bracket_position_to_cache(&cache, &[("O-EXIT", OrderSide::Sell)]);
    client.start().unwrap();

    client.connect().await.unwrap();
    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    assert_eq!(
        sent_order_cloids(&state).await,
        [held_bracket_cloid("TP"), held_bracket_cloid("SL")]
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_checks_held_children_again_after_failed_stream_setup() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Accepted);
    client.start().unwrap();
    state.reject_ws_connections.store(true, Ordering::Relaxed);
    client.connect().await.unwrap_err();
    state.reject_ws_connections.store(false, Ordering::Relaxed);
    add_held_child_status(&state, "SL", "filled").await;

    client.connect().await.unwrap();

    // A child left staged by the first connect would be canceled again with the entry
    let mut entry = historical_order("BTC", 900);
    entry["order"]["cloid"] = json!(held_bracket_cloid("P"));
    entry["order"]["origSz"] = json!("0.0001");
    entry["order"]["sz"] = json!("0.0001");
    entry["status"] = json!("canceled");
    state
        .stream_frames
        .send(order_updates_frame(&[entry]))
        .unwrap();
    let entry_id = ClientOrderId::from("O-HELD-P");

    let mut events = recv_order_events_until(&mut rx, |event| {
        matches!(event, OrderEventAny::Canceled(event) if event.client_order_id == entry_id)
    })
    .await;

    client.disconnect().await.unwrap();
    events.extend(drain_order_events(&mut rx));

    assert!(
        matches!(
            events.as_slice(),
            [
                OrderEventAny::Submitted(submitted),
                OrderEventAny::Canceled(take_profit),
                OrderEventAny::Canceled(entry),
            ] if submitted.client_order_id == ClientOrderId::from("O-HELD-SL")
                && take_profit.client_order_id == ClientOrderId::from("O-HELD-TP")
                && entry.client_order_id == entry_id
        ),
        "{events:?}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[case::closed(&[("O-EXIT", OrderSide::Sell)], false)]
#[case::closed_already_staged(&[("O-EXIT", OrderSide::Sell)], true)]
#[case::later_cycle(&[("O-EXIT", OrderSide::Sell), ("O-NEXT", OrderSide::Buy)], false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_cancels_held_children_when_entry_position_closed(
    #[case] later_fills: &[(&str, OrderSide)],
    #[case] already_staged: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);

    let parent_status = if already_staged {
        OrderStatus::Accepted
    } else {
        OrderStatus::Filled
    };

    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", parent_status);
    client.start().unwrap();

    if already_staged {
        state.reject_ws_connections.store(true, Ordering::Relaxed);
        client.connect().await.unwrap_err();
        state.reject_ws_connections.store(false, Ordering::Relaxed);
        fill_held_bracket_entry(&cache);
    }

    add_held_bracket_position_to_cache(&cache, later_fills);

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let canceled: Vec<_> = drain_order_events(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(event) => Some(event.client_order_id),
            _ => None,
        })
        .collect();

    assert_eq!(
        canceled,
        [
            ClientOrderId::from("O-HELD-TP"),
            ClientOrderId::from("O-HELD-SL"),
        ]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_sends_held_children_when_entry_position_open() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", OrderStatus::Filled);
    add_held_bracket_position_to_cache(&cache, &[]);
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.exchange_request_count.lock().await == 1 },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cold_restart(OrderStatus::Accepted, false, true)]
#[case::already_staged(OrderStatus::Accepted, true, true)]
#[case::cached_canceled(OrderStatus::Canceled, false, true)]
#[case::cached_canceled_unknown_to_venue(OrderStatus::Canceled, false, false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_cancels_held_children_when_entry_closed_unfilled(
    #[case] cached_status: OrderStatus,
    #[case] already_staged: bool,
    #[case] known_to_venue: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_held_bracket_to_cache(&cache, "HYPERLIQUID-001", cached_status);
    client.start().unwrap();

    if already_staged {
        state.reject_ws_connections.store(true, Ordering::Relaxed);
        client.connect().await.unwrap_err();
        state.reject_ws_connections.store(false, Ordering::Relaxed);
    }

    if known_to_venue {
        let cloid = held_bracket_cloid("P");
        let mut entry = historical_order("BTC", 900);
        entry["order"]["cloid"] = json!(cloid);
        entry["order"]["origSz"] = json!("0.0001");
        entry["order"]["sz"] = json!("0.0001");
        entry["status"] = json!("canceled");
        state
            .order_status_cloid_responses
            .lock()
            .await
            .insert(cloid, json!({"status": "order", "order": entry}));
    }

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let events = drain_order_events(&mut rx);
    assert!(
        matches!(
            events.as_slice(),
            [
                OrderEventAny::Canceled(first),
                OrderEventAny::Canceled(second),
            ] if first.client_order_id == ClientOrderId::from("O-HELD-TP")
                && second.client_order_id == ClientOrderId::from("O-HELD-SL")
        ),
        "{events:?}"
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

#[rstest]
#[case::another_account(HeldBracket { account_id: "HYPERLIQUID-002", ..Default::default() })]
#[case::another_client(HeldBracket { client_id: Some("HYPERLIQUID-B"), ..Default::default() })]
#[case::execution_algorithm(HeldBracket { exec_algorithm_id: Some("TWAP"), ..Default::default() })]
#[case::emulated_stop_loss(HeldBracket {
    stop_loss_emulation_trigger: Some(TriggerType::LastPrice),
    ..Default::default()
})]
#[case::purged_take_profit(HeldBracket { is_take_profit_purged: true, ..Default::default() })]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_ignores_bracket_not_held_by_client(#[case] bracket: HeldBracket<'_>) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    add_bracket_to_cache(&cache, &bracket);
    client.start().unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    let lookup_count = state
        .info_requests
        .lock()
        .await
        .iter()
        .filter(|request| request["type"] == "orderStatus")
        .count();
    let events = drain_order_events(&mut rx);
    assert_eq!(lookup_count, 0);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(*state.exchange_request_count.lock().await, 0);
}

fn send_held_order_fill(state: &TestServerState, order: &str, oid: u64, size: &str) {
    let mut fill = user_fill("BTC", oid);
    fill["side"] = json!(if order == "P" { "B" } else { "A" });
    fill["sz"] = json!(size);
    fill["time"] = json!(get_atomic_clock_realtime().get_time_ns().as_millis());
    fill["cloid"] = json!(held_bracket_cloid(order));
    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [fill]}}))
        .unwrap();
}

fn held_take_profit_open_order(oid: u64) -> Value {
    let mut order = historical_order("BTC", oid)["order"].take();
    order["side"] = json!("A");
    order["limitPx"] = json!("110000.0");
    order["origSz"] = json!("0.0001");
    order["sz"] = json!("0.0001");
    order["reduceOnly"] = json!(true);
    order["cloid"] = json!(held_bracket_cloid("TP"));
    order
}

async fn add_held_child_status(state: &TestServerState, child: &str, status: &str) {
    let cloid = held_bracket_cloid(child);
    let mut order = historical_order("BTC", 901);
    order["order"]["cloid"] = json!(cloid);
    order["status"] = json!(status);
    let response = json!({"status": "order", "order": order});
    let mut responses = state.order_status_cloid_responses.lock().await;
    responses.insert(cloid, response);
}

fn drain_order_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<OrderEventAny> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect()
}

fn drain_submitted_ids(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<ClientOrderId> {
    drain_order_events(rx)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Submitted(event) => Some(event.client_order_id),
            _ => None,
        })
        .collect()
}

fn held_bracket_cloid(name: &str) -> String {
    Cloid::from_client_order_id(ClientOrderId::from(format!("O-HELD-{name}"))).to_hex()
}

async fn sent_order_cloids(state: &TestServerState) -> Vec<String> {
    let action = state.last_exchange_action.lock().await;
    action.as_ref().map_or_else(Vec::new, |action| {
        action["orders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|order| order["c"].as_str().unwrap().to_string())
            .collect()
    })
}

fn held_bracket_fill(client_order_id: &str, side: OrderSide) -> OrderFilled {
    OrderFilledSpec::builder()
        .instrument_id(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .client_order_id(ClientOrderId::from(client_order_id))
        .venue_order_id(VenueOrderId::from("900"))
        .account_id(AccountId::from("HYPERLIQUID-001"))
        .trade_id(TradeId::new(format!("T-{client_order_id}")))
        .position_id(PositionId::from("P-HELD"))
        .order_side(side)
        .last_qty(Quantity::from("0.0001"))
        .last_px(Price::from("100000.0"))
        .build()
}

fn fill_held_bracket_entry(cache: &Rc<RefCell<Cache>>) {
    let fill = held_bracket_fill("O-HELD-P", OrderSide::Buy);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();
}

fn add_held_bracket_position_to_cache(
    cache: &Rc<RefCell<Cache>>,
    later_fills: &[(&str, OrderSide)],
) {
    let mut cache = cache.borrow_mut();
    let instrument = cache
        .instrument(&InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .unwrap()
        .clone();
    let entry_fill = held_bracket_fill("O-HELD-P", OrderSide::Buy);
    let mut position = Position::new(&instrument, entry_fill);
    cache.add_position(&position, OmsType::Netting).unwrap();

    for (client_order_id, side) in later_fills {
        let fill = held_bracket_fill(client_order_id, *side);
        position.apply(&fill);
        cache.update_position(&position).unwrap();
    }
}

fn add_held_bracket_to_cache(
    cache: &Rc<RefCell<Cache>>,
    account_id: &str,
    parent_status: OrderStatus,
) {
    let bracket = HeldBracket {
        account_id,
        parent_status,
        ..Default::default()
    };

    add_bracket_to_cache(cache, &bracket);
}

struct HeldBracket<'a> {
    name: &'a str,
    account_id: &'a str,
    client_id: Option<&'a str>,
    parent_status: OrderStatus,
    exec_algorithm_id: Option<&'a str>,
    stop_loss_emulation_trigger: Option<TriggerType>,
    stop_loss_time_in_force: TimeInForce,
    stop_loss_post_only: bool,
    stop_loss_display_qty: Option<Quantity>,
    is_take_profit_purged: bool,
}

impl Default for HeldBracket<'_> {
    fn default() -> Self {
        Self {
            name: "HELD",
            account_id: "HYPERLIQUID-001",
            client_id: None,
            parent_status: OrderStatus::Filled,
            exec_algorithm_id: None,
            stop_loss_emulation_trigger: None,
            stop_loss_time_in_force: TimeInForce::Gtc,
            stop_loss_post_only: false,
            stop_loss_display_qty: None,
            is_take_profit_purged: false,
        }
    }
}

fn add_bracket_to_cache(cache: &Rc<RefCell<Cache>>, bracket: &HeldBracket) {
    let HeldBracket {
        name,
        account_id,
        client_id,
        parent_status,
        exec_algorithm_id,
        stop_loss_emulation_trigger,
        stop_loss_time_in_force,
        stop_loss_post_only,
        stop_loss_display_qty,
        is_take_profit_purged,
    } = *bracket;
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let account_id = AccountId::from(account_id);
    let venue_order_id = VenueOrderId::from("900");
    let parent_id = ClientOrderId::from(format!("O-{name}-P"));
    let take_profit_id = ClientOrderId::from(format!("O-{name}-TP"));
    let stop_loss_id = ClientOrderId::from(format!("O-{name}-SL"));
    let quantity = Quantity::from("0.0001");

    let mut parent_builder = OrderTestBuilder::new(OrderType::Limit);
    parent_builder
        .instrument_id(instrument_id)
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(Price::from("100000.0"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![take_profit_id, stop_loss_id]);

    if let Some(exec_algorithm_id) = exec_algorithm_id {
        parent_builder
            .exec_algorithm_id(ExecAlgorithmId::from(exec_algorithm_id))
            .exec_spawn_id(parent_id);
    }

    let mut parent = parent_builder.build();
    let (trader_id, strategy_id) = (parent.trader_id(), parent.strategy_id());

    let submitted = OrderSubmitted::new(
        trader_id,
        strategy_id,
        instrument_id,
        parent_id,
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    parent.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = OrderAccepted::new(
        trader_id,
        strategy_id,
        instrument_id,
        parent_id,
        venue_order_id,
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    );

    if parent_status != OrderStatus::Submitted {
        parent.apply(OrderEventAny::Accepted(accepted)).unwrap();
    }

    if matches!(
        parent_status,
        OrderStatus::PartiallyFilled | OrderStatus::Filled
    ) {
        let last_qty = if parent_status == OrderStatus::Filled {
            quantity
        } else {
            Quantity::from("0.00005")
        };

        let fill = OrderFilledSpec::builder()
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(parent_id)
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .last_qty(last_qty)
            .last_px(Price::from("100000.0"))
            .build();
        parent.apply(OrderEventAny::Filled(fill)).unwrap();
    }

    if parent_status == OrderStatus::Canceled {
        let canceled = OrderCanceledSpec::builder()
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(parent_id)
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .build();
        parent.apply(OrderEventAny::Canceled(canceled)).unwrap();
    }

    let take_profit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(take_profit_id)
        .side(OrderSide::Sell)
        .quantity(quantity)
        .price(Price::from("110000.0"))
        .reduce_only(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_loss_id])
        .parent_order_id(parent_id)
        .build();

    let order_type = match (stop_loss_post_only, stop_loss_display_qty) {
        (false, None) => OrderType::StopMarket,
        _ => OrderType::StopLimit,
    };

    let mut stop_loss_builder = OrderTestBuilder::new(order_type);
    stop_loss_builder
        .instrument_id(instrument_id)
        .client_order_id(stop_loss_id)
        .side(OrderSide::Sell)
        .quantity(quantity)
        .price(Price::from("89900.0"))
        .trigger_price(Price::from("90000.0"))
        .trigger_type(TriggerType::LastPrice)
        .post_only(stop_loss_post_only)
        .reduce_only(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![take_profit_id])
        .parent_order_id(parent_id);

    if stop_loss_time_in_force == TimeInForce::Gtd {
        stop_loss_builder
            .time_in_force(stop_loss_time_in_force)
            .expire_time(UnixNanos::from(4_102_444_800_000_000_000));
    }

    if let Some(emulation_trigger) = stop_loss_emulation_trigger {
        stop_loss_builder.emulation_trigger(emulation_trigger);
    }

    if let Some(qty) = stop_loss_display_qty {
        stop_loss_builder.display_qty(qty);
    }

    let stop_loss = stop_loss_builder.build();

    let (orders, order_ids) = if is_take_profit_purged {
        (vec![parent, stop_loss], vec![parent_id, stop_loss_id])
    } else {
        (
            vec![parent, take_profit, stop_loss],
            vec![parent_id, stop_loss_id, take_profit_id],
        )
    };

    let order_list = OrderList::new(
        OrderListId::from(format!("OL-{name}").as_str()),
        instrument_id,
        strategy_id,
        order_ids,
        UnixNanos::default(),
    );

    let mut cache = cache.borrow_mut();
    for order in orders {
        cache
            .add_order(order, None, client_id.map(ClientId::from), false)
            .unwrap();
    }

    cache.add_order_list(order_list).unwrap();
}

#[rstest]
#[case::gtc(TimeInForce::Gtc, OrderType::Limit, false)]
#[case::legacy_fok(TimeInForce::Fok, OrderType::Limit, false)]
#[case::legacy_fok_children(TimeInForce::Fok, OrderType::MarketIfTouched, false)]
#[case::quote_parent(TimeInForce::Fok, OrderType::MarketIfTouched, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_restores_market_parent_bracket(
    #[case] market_tif: TimeInForce,
    #[case] take_profit_type: OrderType,
    #[case] quote_parent: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    client.start().unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let account_id = AccountId::from("HYPERLIQUID-001");
    let cid_p = ClientOrderId::new("O-MKT-RST-P");
    let cid_tp = ClientOrderId::new("O-MKT-RST-TP");
    let cid_sl = ClientOrderId::new("O-MKT-RST-SL");

    let (parent_quantity, parent_tif) = if quote_parent {
        let quote = QuoteTick::new(
            instrument_id,
            Price::from("100000.0"),
            Price::from("100001.0"),
            Quantity::from("0.01"),
            Quantity::from("0.02"),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        cache.borrow_mut().add_quote(quote).unwrap();
        (Quantity::from("10.01"), TimeInForce::Gtc)
    } else {
        (Quantity::from("0.0001"), market_tif)
    };

    let mut parent = MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_p,
        OrderSide::Buy,
        parent_quantity,
        parent_tif,
        UUID4::new(),
        UnixNanos::default(),
        false,
        quote_parent,
        Some(ContingencyType::Oto),
        None,
        Some(vec![cid_tp, cid_sl]),
        None,
        None,
        None,
        None,
        None,
    );
    let submitted = OrderSubmitted::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_p,
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );
    parent.apply(OrderEventAny::Submitted(submitted)).unwrap();
    let accepted = OrderAccepted::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_p,
        VenueOrderId::from("900"),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    );
    parent.apply(OrderEventAny::Accepted(accepted)).unwrap();
    let parent = OrderAny::Market(parent);

    let take_profit_tif = if take_profit_type == OrderType::MarketIfTouched {
        TimeInForce::Fok
    } else {
        TimeInForce::Gtc
    };

    let take_profit = OrderTestBuilder::new(take_profit_type)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(cid_tp)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.0001"))
        .price(Price::from("110000.00"))
        .trigger_price(Price::from("110000.00"))
        .trigger_type(TriggerType::LastPrice)
        .time_in_force(take_profit_tif)
        .reduce_only(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![cid_sl])
        .parent_order_id(cid_p)
        .build();
    let stop_loss = OrderAny::StopMarket(StopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_sl,
        OrderSide::Sell,
        Quantity::from("0.0001"),
        Price::from("100000.00"),
        TriggerType::LastPrice,
        market_tif,
        None,
        true,
        market_tif == TimeInForce::Fok,
        None,
        None,
        None,
        Some(ContingencyType::Ouo),
        None,
        Some(vec![cid_tp]),
        Some(cid_p),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    ));

    let order_list = OrderList::new(
        OrderListId::from("bracket-restore-1"),
        instrument_id,
        strategy_id,
        vec![cid_p, cid_sl, cid_tp],
        UnixNanos::default(),
    );

    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(take_profit.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(stop_loss.clone(), None, None, false)
        .unwrap();
    cache.borrow_mut().add_order_list(order_list).unwrap();

    client.connect().await.unwrap();

    if quote_parent {
        let cloid = Cloid::from_client_order_id(cid_p).to_hex();
        let mut update = historical_order("BTC", 900);
        update["order"]["limitPx"] = json!("100001.0");
        update["order"]["origSz"] = json!("0.0001");
        update["order"]["cloid"] = json!(cloid);
        state
            .stream_frames
            .send(order_updates_frame(&[update]))
            .unwrap();

        let (report, events) = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();

            while let Some(event) = rx.recv().await {
                match event {
                    ExecutionEvent::Report(ExecutionReport::Order(report))
                        if report.venue_order_id == VenueOrderId::from("900") =>
                    {
                        return (report, events);
                    }
                    ExecutionEvent::Order(event) => events.push(event),
                    _ => {}
                }
            }

            panic!("Execution channel closed before the venue's filled status report");
        })
        .await
        .expect("quote-denominated parent must retain the venue's filled status report");
        client.disconnect().await.unwrap();

        assert!(client.ws_dispatch_state().lookup_context(&cid_p).is_none());
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from(cloid.as_str()))
        );
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.quantity, Quantity::from("0.0001"));
        assert_eq!(report.filled_qty, Quantity::from("0.0001"));
        assert!(events.is_empty());
        assert_eq!(*state.exchange_request_count.lock().await, 0);
        return;
    }

    // Supported children stay staged until the entry fills
    assert!(client.ws_dispatch_state().lookup_context(&cid_p).is_some());
    assert_eq!(*state.exchange_request_count.lock().await, 0);

    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .all(|event| !matches!(event, ExecutionEvent::Order(OrderEventAny::Denied(_))))
    );

    if market_tif == TimeInForce::Fok {
        let venue_order_id = VenueOrderId::from("901");
        let cloid = Cloid::from_client_order_id(cid_sl).to_hex();
        let mut stop_update = historical_order("BTC", 901);
        stop_update["order"]["side"] = json!("A");
        stop_update["order"]["sz"] = json!("0.0001");
        stop_update["order"]["origSz"] = json!("0.0001");
        stop_update["order"]["reduceOnly"] = json!(true);
        stop_update["order"]["cloid"] = json!(cloid);
        stop_update["status"] = json!("open");
        *state.frontend_open_orders_response.lock().await =
            Some(json!([stop_update["order"].clone()]));
        let startup_orders = client
            .generate_mass_status(None)
            .await
            .unwrap()
            .unwrap()
            .order_reports();
        let startup_report = startup_orders.get(&venue_order_id).unwrap();
        assert_eq!(
            startup_report.client_order_id,
            Some(ClientOrderId::from(cloid.as_str()))
        );
        assert_eq!(startup_report.order_status, OrderStatus::Accepted);

        state
            .stream_frames
            .send(order_updates_frame(&[stop_update]))
            .unwrap();

        let report = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = rx.recv().await {
                if let ExecutionEvent::Report(ExecutionReport::Order(report)) = event
                    && report.venue_order_id == venue_order_id
                {
                    return report;
                }
            }

            panic!("Execution channel closed before the legacy stop report");
        })
        .await
        .unwrap();

        assert_eq!(report.client_order_id, startup_report.client_order_id);
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.order_status, OrderStatus::Accepted);
    }

    let mut parent_fill = user_fill("BTC", 900);
    parent_fill["sz"] = json!("0.0001");
    parent_fill["time"] = json!(get_atomic_clock_realtime().get_time_ns().as_millis());
    parent_fill["cloid"] = json!(Cloid::from_client_order_id(cid_p).to_hex());
    state
        .stream_frames
        .send(json!({"channel": "user", "data": {"fills": [parent_fill]}}))
        .unwrap();

    if take_profit_tif == TimeInForce::Fok {
        let events = recv_order_events_until(
            &mut rx,
            |event| matches!(event, OrderEventAny::Filled(fill) if fill.client_order_id == cid_p),
        )
        .await;
        client.disconnect().await.unwrap();

        assert!(matches!(
            events.as_slice(),
            [OrderEventAny::Filled(fill)] if fill.client_order_id == cid_p
        ));
        assert_eq!(*state.exchange_request_count.lock().await, 0);
        return;
    }

    wait_until_async(
        || async { state.last_exchange_action.lock().await.is_some() },
        Duration::from_secs(5),
    )
    .await;
    let action = state.last_exchange_action.lock().await.clone().unwrap();

    let wire_cloids = action["orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|order| order["c"].as_str().unwrap())
        .collect::<Vec<_>>();
    let mut expected_cloids = vec![Cloid::from_client_order_id(cid_tp).to_hex()];
    if market_tif == TimeInForce::Gtc {
        expected_cloids.push(Cloid::from_client_order_id(cid_sl).to_hex());
    }

    assert_eq!(wire_cloids, expected_cloids);
    assert_eq!(*state.exchange_request_count.lock().await, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_account_perp_endpoint_failure_emits_no_state() {
    // Mirror of the existing spot-failure test but the perp clearinghouse
    // returns a malformed payload. The spawned task must bail before emitting
    // an AccountState. A regression that swallows the perp parse error would
    // emit a partially-populated state derived only from the spot side.
    let state = TestServerState::default();
    // ClearinghouseState defaults most fields, so provide a value with the
    // wrong type on a field whose default cannot absorb it.
    *state.perp_clearinghouse_response.lock().await = Some(json!({
        "assetPositions": "this-should-be-an-array"
    }));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*HYPERLIQUID_CLIENT_ID),
        AccountId::from("HYPERLIQUID-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    client.query_account(cmd).unwrap();

    let events = drain_settled_events(&client, &mut rx).await;
    assert!(
        events.is_empty(),
        "no AccountState should be emitted on perp parse failure, was {events:?}"
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_reports_retains_open_reports_outside_time_range(
    #[values(false, true)] worker: bool,
) {
    // Mock a frontendOpenOrders payload with three orders so time bounds can prove that every
    // non-closed report remains authoritative regardless of its last update.
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([
        {
            "coin": "BTC", "side": "B", "limitPx": "95000.0", "sz": "0.001",
            "oid": 100_001_u64, "timestamp": 1_700_000_000_000_u64, "origSz": "0.001",
        },
        {
            "coin": "BTC", "side": "B", "limitPx": "95100.0", "sz": "0.002",
            "oid": 100_002_u64, "timestamp": 1_700_000_010_000_u64, "origSz": "0.002",
        },
        {
            "coin": "BTC", "side": "B", "limitPx": "95200.0", "sz": "0.003",
            "oid": 100_003_u64, "timestamp": 1_700_000_020_000_u64, "origSz": "0.003",
        },
    ]));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd_all = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)),
        None,
        None,
        None,
        None,
        None,
    );
    let reports = generate_order_reports(&client, &cmd_all, worker)
        .await
        .unwrap();
    assert_eq!(reports.len(), 3);

    // Set the cutoff between the first and second order.
    let cutoff = UnixNanos::from(1_700_000_005_000_000_000_u64);

    let cmd_start = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)),
        Some(cutoff),
        None,
        None,
        None,
        None,
    );
    let reports = generate_order_reports(&client, &cmd_start, worker)
        .await
        .unwrap();
    assert_eq!(reports.len(), 3);

    // Set the end before the third order.
    let end = UnixNanos::from(1_700_000_015_000_000_000_u64);

    let cmd_end = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)),
        None,
        Some(end),
        None,
        None,
        None,
    );
    let reports = generate_order_reports(&client, &cmd_end, worker)
        .await
        .unwrap();
    assert_eq!(reports.len(), 3);

    // Both bounds still retain all non-closed reports.
    let cmd_both = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)),
        Some(cutoff),
        Some(end),
        None,
        None,
        None,
    );
    let reports = generate_order_reports(&client, &cmd_both, worker)
        .await
        .unwrap();
    assert_eq!(reports.len(), 3);
    assert_eq!(
        reports
            .iter()
            .map(|report| report.venue_order_id)
            .collect::<Vec<_>>(),
        vec![
            VenueOrderId::from("100001"),
            VenueOrderId::from("100002"),
            VenueOrderId::from("100003"),
        ],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_fill_reports_filters_time_range(#[values(false, true)] worker: bool) {
    let state = TestServerState::default();
    *state.user_fills_response.lock().await = Some(json!([
        {
            "coin": "BTC", "px": "50000.0", "sz": "0.001", "side": "B",
            "time": 1_700_000_000_000_u64, "startPosition": "0",
            "dir": "Open Long", "closedPnl": "0", "hash": "0xaaaa",
            "oid": 1_u64, "crossed": true, "fee": "0.01", "tid": 1_u64,
            "feeToken": "USDC",
        },
        {
            "coin": "BTC", "px": "50100.0", "sz": "0.002", "side": "B",
            "time": 1_700_000_010_000_u64, "startPosition": "0",
            "dir": "Open Long", "closedPnl": "0", "hash": "0xbbbb",
            "oid": 2_u64, "crossed": true, "fee": "0.02", "tid": 2_u64,
            "feeToken": "USDC",
        },
        {
            "coin": "BTC", "px": "50200.0", "sz": "0.003", "side": "B",
            "time": 1_700_000_020_000_u64, "startPosition": "0",
            "dir": "Open Long", "closedPnl": "0", "hash": "0xcccc",
            "oid": 3_u64, "crossed": true, "fee": "0.03", "tid": 3_u64,
            "feeToken": "USDC",
        },
    ]));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cutoff = UnixNanos::from(1_700_000_005_000_000_000_u64);
    let end = UnixNanos::from(1_700_000_015_000_000_000_u64);

    let cmd_none = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let reports = generate_fills(&client, cmd_none, worker).await.unwrap();
    assert_eq!(reports.len(), 3, "no filter must return every fill");

    let cmd_start = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        Some(cutoff),
        None,
        None,
        None,
        None,
    );
    let reports = generate_fills(&client, cmd_start, worker).await.unwrap();
    assert_eq!(reports.len(), 2);

    let cmd_end = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        Some(end),
        None,
        None,
        None,
    );
    let reports = generate_fills(&client, cmd_end, worker).await.unwrap();
    assert_eq!(reports.len(), 2);

    let cmd_both = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        Some(cutoff),
        Some(end),
        None,
        None,
        None,
    );
    let reports = generate_fills(&client, cmd_both, worker).await.unwrap();
    assert_eq!(reports.len(), 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_fill_reports_resolves_cached_client_order_id(
    #[values(false, true)] worker: bool,
    #[values(false, true)] cached: bool,
    #[values(false, true)] with_cloid: bool,
) {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let native_id = order.client_order_id();
    let cloid = Cloid::from_client_order_id(native_id).to_hex();
    let mut fills = query_recovery_fills();
    if with_cloid {
        for fill in fills.as_array_mut().unwrap() {
            fill["cloid"] = json!(cloid);
        }
    }

    *state.user_fills_response.lock().await = Some(fills);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("HYPERLIQUID-001");
    add_test_account_to_cache(&cache, account_id);
    client.connect().await.unwrap();

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let receipt = if worker {
        let task = client.generate_fill_reports_task(&cmd).unwrap();
        tokio::spawn(task.collection).await.unwrap();
        Some(task.finish)
    } else {
        None
    };

    if cached {
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .add_venue_order_id(&native_id, &VenueOrderId::from("900029"), false)
            .unwrap();
    }

    let reports = if let Some(finish) = receipt {
        finish().unwrap()
    } else {
        generate_fills(&client, cmd, false).await.unwrap()
    };

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let manager = ExecutionManager::new(clock, cache, ExecutionManagerConfig::default()).unwrap();

    let expected_id = cached.then_some(native_id);

    assert_eq!(reports.len(), 2);

    for mut report in reports {
        assert_eq!(report.client_order_id, expected_id);
        assert_eq!(report.venue_order_id, VenueOrderId::from("900029"));
        manager
            .prepare_position_fill_report(&mut report, &[])
            .unwrap();
        assert_eq!(report.client_order_id, expected_id);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_fill_reports_recognizes_position_fills_after_order_purge(
    #[values(false, true)] worker: bool,
) {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let native_id = order.client_order_id();
    let cloid = Cloid::from_client_order_id(native_id).to_hex();
    let mut fills = query_recovery_fills();
    for fill in fills.as_array_mut().unwrap() {
        fill["cloid"] = json!(cloid);
    }

    *state.user_fills_response.lock().await = Some(fills);
    let (mut client, mut rx, cache, mut engine) = query_recovery_client(state, order).await;
    let venue_order_id = VenueOrderId::from("900029");
    client
        .query_order(make_query_order_cmd(native_id, Some(venue_order_id)))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let applied = apply_query_events(&mut engine, &mut rx);
    cache.borrow_mut().purge_order(native_id, false).unwrap();

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = generate_fills(&client, cmd, worker).await.unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();

    assert_eq!(applied.len(), 2);
    assert!(cache.borrow().order(&native_id).is_none());
    assert_eq!(cache.borrow().client_order_id(&venue_order_id), None);
    assert_eq!(reports.len(), 2);

    for report in reports {
        assert!(manager.position_contains_fill_report(&report));
        assert_eq!(report.client_order_id, None);
    }

    {
        let cache = cache.borrow();
        let positions = cache.positions_open(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.00100"));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.008 USDC")]);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::external(false, true)]
#[case::retained(true, true)]
#[case::retained_fill_only(true, false)]
#[case::external_fill_only(false, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_reconciles_fill_cloid(
    #[case] cached: bool,
    #[case] with_order_report: bool,
) {
    let state = query_recovery_state().await;
    let order = query_recovery_order();
    let native_id = order.client_order_id();
    let cloid = Cloid::from_client_order_id(native_id).to_hex();
    let raw_id = ClientOrderId::from(cloid.as_str());
    let mut fills = query_recovery_fills();
    for fill in fills.as_array_mut().unwrap() {
        fill["cloid"] = json!(cloid);
    }

    let mut invalid = fills.clone();
    invalid[1]["fee"] = json!("100000000000000");
    *state.user_fills_response.lock().await = Some(invalid);
    let mut historical = historical_order("BTC", 900_029);
    historical["order"]["cloid"] = json!(cloid);
    historical["order"]["limitPx"] = json!("92000");
    historical["order"]["origSz"] = json!("0.001");
    historical["statusTimestamp"] = json!(1_700_000_002_000_u64);
    let mut accepted = historical.clone();
    accepted["order"]["sz"] = json!("0.001");
    accepted["status"] = json!("open");
    accepted["statusTimestamp"] = json!(1_700_000_000_000_u64);
    *state.historical_orders_response.lock().await = Some(if with_order_report {
        json!([historical, accepted])
    } else {
        json!([])
    });

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    if cached {
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .add_venue_order_id(&native_id, &VenueOrderId::from("900029"), false)
            .unwrap();
    }

    client.connect().await.unwrap();

    let reconciles = cached || with_order_report;
    let failed = client.generate_mass_status(None).await;

    if reconciles {
        let error = format!("{:#}", failed.unwrap_err());
        assert!(error.contains("venue order 900029"));
        assert!(error.contains("Failed to create commission from fee"));
    } else {
        let incomplete = failed.unwrap().unwrap();
        assert!(!incomplete.reports_complete());
        assert_eq!(
            incomplete.fill_reports()[&VenueOrderId::from("900029")].len(),
            1
        );
    }

    if cached {
        let cache = cache.borrow();
        let order = cache.order_ref(&native_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.filled_qty(), Quantity::from("0.00000"));
        assert!(order.trade_ids().is_empty());
        assert!(order.commissions().is_empty());
    }

    *state.user_fills_response.lock().await = Some(fills);
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    let result = manager.reconcile_execution_mass_status(&mass, &engine);

    let replay = manager.reconcile_execution_mass_status(&mass, &engine);
    assert!(
        replay
            .events
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_)))
    );

    let expected_id = if cached { native_id } else { raw_id };
    let fill_reports = mass.fill_reports();
    let reports = fill_reports.get(&VenueOrderId::from("900029")).unwrap();
    let order_reports = mass.order_reports();

    assert_eq!(order_reports.len(), usize::from(with_order_report));

    if with_order_report {
        assert_eq!(
            order_reports[&VenueOrderId::from("900029")].client_order_id,
            Some(raw_id)
        );
    }

    assert_eq!(reports.len(), 2);

    for report in reports {
        assert_eq!(report.client_order_id, Some(raw_id));
    }

    let fill_ids: Vec<_> = result
        .events
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .map(OrderEventAny::client_order_id)
        .collect();

    assert_eq!(
        fill_ids,
        if reconciles {
            vec![expected_id; 2]
        } else {
            vec![]
        }
    );
    assert_eq!(
        result.external_orders.len(),
        usize::from(!cached && with_order_report)
    );
    let cache = cache.borrow();
    assert_eq!(
        cache.orders(None, None, None, None, None).len(),
        usize::from(reconciles)
    );

    if reconciles {
        let order = cache.order(&expected_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("0.00100"));
        assert_eq!(order.avg_px(), Some(dec!(90600)));
        assert_eq!(order.trade_ids().len(), 2);
        assert_eq!(
            order.commissions().get(&Currency::USDC()),
            Some(&Money::from("0.008 USDC"))
        );
        assert_eq!(
            cache.client_order_id(&VenueOrderId::from("900029")),
            Some(&expected_id)
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_skips_inactive_cached_builder_dexes() {
    let state = TestServerState::default();
    let builder_metas = (0..200).map(|index| {
        json!({
            "universe": [{
                "name": format!("dex{index}:COIN{index}"),
                "szDecimals": 5,
                "maxLeverage": 10,
            }],
        })
    });
    *state.all_perp_metas_response.lock().await = Some(perp_metas(builder_metas));
    *state.historical_orders_response.lock().await =
        Some(json!([historical_order("vntls:TOKEN", 1)]));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    state.info_requests.lock().await.clear();
    state
        .reject_dex_info_requests
        .store(true, Ordering::Relaxed);

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let requests = state.info_requests.lock().await.clone();
    let request_types = requests
        .iter()
        .filter_map(|request| request.get("type").and_then(Value::as_str))
        .collect::<Vec<_>>();

    assert!(mass.order_reports().is_empty());
    assert!(mass.fill_reports().is_empty());
    assert!(mass.position_reports().is_empty());
    assert_eq!(
        request_types,
        // History is fetched before fills so the fills cover every fill a history row implies
        vec![
            "historicalOrders",
            "userFills",
            "frontendOpenOrders",
            "clearinghouseState",
            "spotClearinghouseState",
        ]
    );
    assert!(requests.iter().all(|request| request.get("dex").is_none()));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::historical_orders(true)]
#[case::user_fills(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_queries_each_active_builder_dex_once(
    #[case] use_historical_orders: bool,
) {
    let state = TestServerState::default();
    *state.all_perp_metas_response.lock().await = Some(perp_metas([
        builder_perp_meta("idle", &["NEVER"]),
        builder_perp_meta("xyz", &["ONE", "TWO"]),
    ]));
    state
        .rejected_dex_info_requests
        .lock()
        .await
        .insert("idle".to_string());

    if use_historical_orders {
        *state.historical_orders_response.lock().await = Some(json!([
            historical_order("xyz:ONE", 8_001),
            historical_order("xyz:TWO", 8_002),
        ]));
    } else {
        *state.user_fills_response.lock().await = Some(json!([
            user_fill("xyz:ONE", 8_001),
            user_fill("xyz:TWO", 8_002),
        ]));
    }
    state
        .frontend_open_orders_dex_responses
        .lock()
        .await
        .insert("xyz".to_string(), json!([frontend_order("xyz:ONE", 9_001)]));
    state
        .perp_clearinghouse_dex_responses
        .lock()
        .await
        .insert("xyz".to_string(), clearinghouse_position("xyz:ONE"));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let requests = state.info_requests.lock().await.clone();
    let xyz_requests = requests
        .iter()
        .filter(|request| request.get("dex") == Some(&json!("xyz")))
        .collect::<Vec<_>>();
    let historical_count = requests
        .iter()
        .filter(|request| request.get("type") == Some(&json!("historicalOrders")))
        .count();
    let fills_count = requests
        .iter()
        .filter(|request| request.get("type") == Some(&json!("userFills")))
        .count();
    let positions = mass.position_reports();

    assert!(
        mass.reports_complete(),
        "below-cap responses with decodable rows prove coverage",
    );

    assert!(
        mass.order_reports()
            .contains_key(&VenueOrderId::from("9001"))
    );
    assert_eq!(
        mass.fill_reports().len(),
        if use_historical_orders { 0 } else { 2 }
    );
    assert_eq!(
        positions
            .get(&InstrumentId::from("xyz:ONE-USD-PERP.HYPERLIQUID"))
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(xyz_requests.len(), 2);
    assert_eq!(
        xyz_requests
            .iter()
            .filter(|request| request.get("type") == Some(&json!("frontendOpenOrders")))
            .count(),
        1
    );
    assert_eq!(
        xyz_requests
            .iter()
            .filter(|request| request.get("type") == Some(&json!("clearinghouseState")))
            .count(),
        1
    );
    assert_eq!(historical_count, 1);
    assert_eq!(fills_count, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::historical_orders(true, 64, false)]
#[case::user_fills(false, 2, false)]
#[case::unmapped_spot_balance(true, 2, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_uses_snapshots_for_saturated_history(
    #[case] saturate_historical_orders: bool,
    #[case] builders: usize,
    #[case] unmapped_spot_balance: bool,
) {
    let state = TestServerState::default();
    *state.all_perp_metas_response.lock().await =
        Some(perp_metas([builder_perp_meta("old", &["LIVE"])]));
    let builder_dexes: AHashSet<_> = std::iter::once("old".to_string())
        .chain((1..builders).map(|index| format!("inactive{index}")))
        .collect();
    *state.perp_dexs_response.lock().await = Some(Value::Array(
        std::iter::once(Value::Null)
            .chain(builder_dexes.iter().map(|dex| json!({"name": dex})))
            .collect(),
    ));

    if saturate_historical_orders {
        *state.historical_orders_response.lock().await = Some(Value::Array(
            (0..2_000).map(|oid| historical_order("BTC", oid)).collect(),
        ));
    } else {
        *state.user_fills_response.lock().await = Some(Value::Array(
            (0..2_000).map(|oid| user_fill("BTC", oid)).collect(),
        ));
    }

    let mut builder_order = frontend_order("old:LIVE", 9_999);
    builder_order["side"] = json!("A");
    builder_order["limitPx"] = json!("123.4");
    builder_order["orderType"] = json!("Stop Limit");
    builder_order["triggerPx"] = json!("125.0");
    builder_order["sz"] = json!("0.075");
    builder_order["origSz"] = json!("0.2");
    builder_order["reduceOnly"] = json!(true);
    state
        .frontend_open_orders_dex_responses
        .lock()
        .await
        .insert("old".to_string(), json!([builder_order]));
    state
        .perp_clearinghouse_dex_responses
        .lock()
        .await
        .insert("old".to_string(), clearinghouse_position("old:LIVE"));
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order("BTC", 8_001)]));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));
    if unmapped_spot_balance {
        *state.spot_clearinghouse_response.lock().await = Some(json!({
            "balances": [
                { "coin": "NOCOIN", "token": 999, "total": "10", "hold": "0", "entryNtl": "0" },
            ],
        }));
    }

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account = AccountId::from("HYPERLIQUID-001");
    add_test_account_to_cache(&cache, account);
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();
    state.ws_subscriptions.lock().await.clear();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let requests = state.info_requests.lock().await.clone();
    let subscriptions = state.ws_subscriptions.lock().await.clone();
    tokio::time::timeout(Duration::from_secs(15), state.ws_snapshot_closed.notified())
        .await
        .expect("reconciliation connection should close");

    let dex_subscriptions: Vec<_> = subscriptions
        .iter()
        .filter(|subscription| subscription["type"] == "openOrders")
        .map(|subscription| subscription["dex"].as_str().unwrap().to_string())
        .collect();
    let subscribed_dexes: AHashSet<_> = dex_subscriptions.iter().cloned().collect();
    let order = &mass.order_reports()[&VenueOrderId::from("9999")];
    let builder_instrument = InstrumentId::from("old:LIVE-USD-PERP.HYPERLIQUID");
    let position = &mass.position_reports()[&builder_instrument][0];

    assert!(
        !mass.reports_complete(),
        "a venue-capped history response cannot prove coverage",
    );
    assert_eq!(
        mass.lookback_start(),
        (!saturate_historical_orders).then_some(UnixNanos::from(1_700_000_000_000_000_000)),
    );
    assert_eq!(order.account_id, account);
    assert_eq!(order.instrument_id, builder_instrument);
    assert_eq!(order.order_status, OrderStatus::Accepted);
    assert_eq!(order.order_side, Some(OrderSide::Sell));
    assert_eq!(order.order_type, OrderType::StopLimit);
    assert_eq!(order.price.unwrap().as_decimal(), dec!(123.4));
    assert_eq!(order.trigger_price.unwrap().as_decimal(), dec!(125));
    assert_eq!(order.quantity.as_decimal(), dec!(0.2));
    assert_eq!(order.filled_qty.as_decimal(), dec!(0));
    assert!(order.reduce_only);
    assert_eq!(position.account_id, account);
    assert_eq!(position.instrument_id, builder_instrument);
    assert_eq!(position.position_side, PositionSide::Long);
    assert_eq!(position.quantity.as_decimal(), dec!(0.1));
    assert_eq!(position.avg_px_open, Some(dec!(100)));
    assert!(
        mass.order_reports()
            .contains_key(&VenueOrderId::from("8001"))
    );
    assert_eq!(
        mass.position_reports()[&InstrumentId::from("BTC-USD-PERP.HYPERLIQUID")][0]
            .quantity
            .as_decimal(),
        dec!(0.1)
    );

    if !saturate_historical_orders {
        assert_eq!(
            mass.fill_reports().len(),
            2_000,
            "valid rows are preserved when the snapshot is marked incomplete",
        );
    }

    assert_eq!(
        requests
            .iter()
            .map(|request| request["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "historicalOrders",
            "userFills",
            "perpDexs",
            "frontendOpenOrders",
            "spotClearinghouseState"
        ]
    );
    assert_eq!(requests[3].get("dex"), None);
    assert_eq!(dex_subscriptions.len(), builders);
    assert_eq!(subscribed_dexes, builder_dexes);
    assert_eq!(
        subscriptions
            .iter()
            .filter(|subscription| subscription["type"] == "allDexsClearinghouseState")
            .count(),
        1,
    );
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 2);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cancel_mass_status_closes_snapshot_connection() {
    let state = capped_builder_snapshot_state().await;
    state
        .ws_omit_open_orders_snapshot
        .store(true, Ordering::Relaxed);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.ws_subscriptions.lock().await.clear();

    tokio::select! {
        result = client.generate_mass_status(None) => panic!("mass status ended before cancellation: {result:?}"),
        () = wait_for_reconciliation_subscription(&state) => {}
    }
    tokio::time::timeout(Duration::from_secs(15), state.ws_snapshot_closed.notified())
        .await
        .expect("cancelling mass status must close its WebSocket");
    state
        .ws_omit_open_orders_snapshot
        .store(false, Ordering::Relaxed);

    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(15), state.ws_snapshot_closed.notified())
        .await
        .expect("reconciliation connection should close");

    assert!(!mass.reports_complete());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 3);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_mass_status_snapshot_timeout_closes_connection() {
    let state = capped_builder_snapshot_state().await;
    state
        .ws_omit_open_orders_snapshot
        .store(true, Ordering::Relaxed);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let error = {
        let reporting = client.generate_mass_status(None);
        tokio::pin!(reporting);
        tokio::select! {
            result = &mut reporting => panic!("mass status ended before time advanced: {result:?}"),
            () = wait_for_reconciliation_subscription(&state) => {}
        }

        tokio::time::pause();
        with_clock_hold("expired snapshot must close its WebSocket", async {
            tokio::time::advance(Duration::from_secs(21)).await;

            // The close waits on short timers, so step the held clock through them
            for _ in 0..100 {
                tokio::time::advance(Duration::from_millis(10)).await;
            }

            state.ws_snapshot_closed.notified().await;
        })
        .await;

        tokio::time::resume();

        tokio::time::timeout(Duration::from_secs(15), reporting)
            .await
            .expect("mass status must report an expired snapshot")
            .unwrap_err()
    };

    assert_eq!(
        error.chain().nth(1).unwrap().to_string(),
        "timed out collecting Hyperliquid reconciliation snapshots"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::order(false, "failed to generate snapshot order status reports")]
#[case::position(true, "failed to generate position status reports")]
#[tokio::test]
async fn test_mass_status_rejects_unusable_snapshot_rows(
    #[case] position: bool,
    #[case] expected_error: &str,
) {
    let state = capped_builder_snapshot_state().await;
    *state.all_perp_metas_response.lock().await =
        Some(perp_metas([builder_perp_meta("old", &["LIVE"])]));

    if position {
        let mut snapshot = clearinghouse_position("old:LIVE");
        snapshot["assetPositions"][0]["position"]["szi"] = json!("unusable");
        state
            .perp_clearinghouse_dex_responses
            .lock()
            .await
            .insert("old".into(), snapshot);
    } else {
        let mut order = frontend_order("old:LIVE", 9_999);
        order["sz"] = json!("unusable");
        state
            .frontend_open_orders_dex_responses
            .lock()
            .await
            .insert("old".into(), json!([order]));
    }

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let error = client.generate_mass_status(None).await.unwrap_err();

    tokio::time::timeout(Duration::from_secs(15), state.ws_snapshot_closed.notified())
        .await
        .expect("snapshot WebSocket should close despite unusable rows");
    assert_eq!(error.to_string(), expected_error);

    client.disconnect().await.unwrap();
}

async fn capped_builder_snapshot_state() -> TestServerState {
    let state = TestServerState::default();
    *state.historical_orders_response.lock().await = Some(Value::Array(
        (0..2_000).map(|oid| historical_order("BTC", oid)).collect(),
    ));
    *state.perp_dexs_response.lock().await = Some(json!([null, {"name": "old"}]));
    state
}

async fn wait_for_reconciliation_subscription(state: &TestServerState) {
    wait_until_async(
        || async {
            state
                .ws_subscriptions
                .lock()
                .await
                .iter()
                .any(|subscription| subscription["type"] == "allDexsClearinghouseState")
        },
        Duration::from_secs(15),
    )
    .await;
}

#[rstest]
#[case::historical_orders(true)]
#[case::user_fills(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_saturated_history_uses_configured_perp_dexes(
    #[case] saturate_historical_orders: bool,
    #[values(false, true)] default_only: bool,
) {
    let state = TestServerState::default();
    *state.all_perp_metas_response.lock().await = Some(perp_metas([
        builder_perp_meta("old", &["LIVE"]),
        builder_perp_meta("xyz", &["ONE"]),
    ]));
    *state.perp_dexs_response.lock().await = Some(json!([null, {"name": "old"}, {"name": "xyz"}]));

    if saturate_historical_orders {
        let mut rows: Vec<Value> = (0..1_999).map(|oid| historical_order("BTC", oid)).collect();
        rows.push(historical_order("old:LIVE", 7_777));
        *state.historical_orders_response.lock().await = Some(Value::Array(rows));
        *state.user_fills_response.lock().await = Some(json!([user_fill("old:LIVE", 7_777)]));
    } else {
        let mut fills: Vec<Value> = (0..1_999).map(|oid| user_fill("BTC", oid)).collect();
        fills.push(user_fill("old:LIVE", 7_777));
        *state.user_fills_response.lock().await = Some(Value::Array(fills));
        *state.historical_orders_response.lock().await =
            Some(json!([historical_order("old:LIVE", 7_777)]));
    }
    state
        .frontend_open_orders_dex_responses
        .lock()
        .await
        .insert(
            "old".to_string(),
            json!([frontend_order("old:LIVE", 9_999)]),
        );
    state
        .frontend_open_orders_dex_responses
        .lock()
        .await
        .insert("xyz".to_string(), json!([frontend_order("xyz:ONE", 8_888)]));
    state
        .perp_clearinghouse_dex_responses
        .lock()
        .await
        .insert("old".to_string(), clearinghouse_position("old:LIVE"));
    state
        .perp_clearinghouse_dex_responses
        .lock()
        .await
        .insert("xyz".to_string(), clearinghouse_position("xyz:ONE"));

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(if default_only {
        Vec::new()
    } else {
        vec!["xyz".to_string()]
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let requests = state.info_requests.lock().await.clone();

    assert!(
        !requests
            .iter()
            .any(|request| request.get("type") == Some(&json!("perpDexs"))),
        "configured perp_dexes must skip perpDexs discovery at the history cap"
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.get("dex") == Some(&json!("old"))),
        "excluded builder dex must not be queried"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.get("dex") == Some(&json!("xyz")))
            .count(),
        if default_only { 0 } else { 2 }
    );
    assert_eq!(
        mass.order_reports()
            .contains_key(&VenueOrderId::from("8888")),
        !default_only
    );
    assert!(
        !mass
            .order_reports()
            .contains_key(&VenueOrderId::from("9999"))
    );
    assert!(
        !mass
            .order_reports()
            .contains_key(&VenueOrderId::from("7777"))
    );
    assert!(
        !mass
            .fill_reports()
            .contains_key(&VenueOrderId::from("7777"))
    );
    assert_eq!(
        mass.fill_reports().len(),
        if saturate_historical_orders { 0 } else { 1_999 }
    );
    assert_eq!(
        mass.position_reports()
            .contains_key(&InstrumentId::from("xyz:ONE-USD-PERP.HYPERLIQUID")),
        !default_only
    );
    assert!(
        !mass
            .position_reports()
            .contains_key(&InstrumentId::from("old:LIVE-USD-PERP.HYPERLIQUID"))
    );
    assert!(!mass.reports_complete());
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::fills_below_cap(false, 1_999)]
#[case::fills_at_cap(false, 2_000)]
#[case::historical_orders_below_cap(true, 1_999)]
#[case::historical_orders_at_cap(true, 2_000)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_declares_capped_history_window(
    #[case] saturate_historical_orders: bool,
    #[case] response_len: u64,
    #[values(false, true)] usable_edge: bool,
) {
    let state = TestServerState::default();
    let edge_ms = 1_754_000_000_001_u64;

    let fill_count = if saturate_historical_orders {
        4
    } else {
        response_len
    };

    let mut fills: Vec<_> = (1..=fill_count)
        .map(|oid| {
            let mut fill = user_fill("BTC", oid);
            fill["time"] = json!(edge_ms + 20);
            fill
        })
        .collect();

    for fill in &mut fills[1..3] {
        fill["time"] = json!(edge_ms);
        if !usable_edge {
            fill["coin"] = json!("NOCOIN");
        }
    }

    let history_count = if saturate_historical_orders {
        response_len
    } else {
        4
    };

    let historical_orders: Vec<_> = (1..=history_count)
        .map(|oid| {
            let mut order = historical_order("BTC", oid);
            order["statusTimestamp"] = json!(edge_ms + 20);
            order
        })
        .collect();

    *state.user_fills_response.lock().await = Some(Value::Array(fills));
    *state.historical_orders_response.lock().await = Some(Value::Array(historical_orders));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();

    let edge = UnixNanos::from(1_754_000_000_001_000_000);
    let fill_reports = mass.fill_reports();
    let order_reports = mass.order_reports();
    let spanning_order = &order_reports[&VenueOrderId::from("1")];
    let capped = response_len == 2_000;

    assert_eq!(mass.lookback_start(), capped.then_some(edge));
    assert_eq!(mass.reports_complete(), !capped && usable_edge);
    assert_eq!(
        fill_reports.values().map(Vec::len).sum::<usize>(),
        usize::try_from(fill_count).unwrap() - if usable_edge { 0 } else { 2 },
    );
    assert_eq!(
        fill_reports
            .values()
            .flatten()
            .filter(|fill| fill.ts_event == edge)
            .count(),
        if usable_edge { 2 } else { 0 },
    );
    assert_eq!(spanning_order.order_status, OrderStatus::Filled);
    assert_eq!(spanning_order.filled_qty, Quantity::from("0.10000"));
    assert_eq!(
        spanning_order.ts_accepted,
        UnixNanos::from(1_700_000_000_000_000_000),
    );
    assert_eq!(
        spanning_order.ts_last,
        UnixNanos::from(1_754_000_000_021_000_000),
    );
}

#[rstest]
#[case::complete(false, false, false)]
#[case::capped(true, false, false)]
#[case::complete_cached(false, true, false)]
#[case::capped_cached(true, true, false)]
#[case::capped_cached_flat(true, true, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_capped_history_projects_fills_order_only(
    #[case] capped: bool,
    #[case] cached: bool,
    #[case] explicit_flat: bool,
) {
    let state = TestServerState::default();
    let mut opening_order = historical_order("BTC", 1);
    opening_order["order"]["orderType"] = json!("Market");
    opening_order["order"]["tif"] = json!("Ioc");
    *state.user_fills_response.lock().await = Some(json!([user_fill("BTC", 1)]));
    *state.historical_orders_response.lock().await = Some(json!([opening_order.clone()]));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    client.connect().await.unwrap();
    let initial_mass = if cached {
        client.generate_mass_status(None).await.unwrap()
    } else {
        None
    };

    let mut closing_fill = user_fill("BTC", 2);
    closing_fill["side"] = json!("A");
    closing_fill["time"] = json!(1_700_000_001_000_u64);
    closing_fill["startPosition"] = json!("0.10000");
    closing_fill["dir"] = json!("Close Long");
    let mut closing_order = historical_order("BTC", 2);
    closing_order["order"]["side"] = json!("A");
    closing_order["order"]["orderType"] = json!("Market");
    closing_order["order"]["tif"] = json!("Ioc");
    closing_order["statusTimestamp"] = json!(1_700_000_001_001_u64);
    let mut fills = vec![closing_fill];
    let mut orders = vec![closing_order];

    if capped {
        fills.extend((3..2_002).map(|oid| {
            let mut fill = user_fill("ETH", oid);
            fill["time"] = json!(1_700_000_002_000_u64);
            fill
        }));
    } else {
        fills.insert(0, user_fill("BTC", 1));
        orders.insert(0, opening_order);
    }

    *state.user_fills_response.lock().await = Some(Value::Array(fills));
    *state.historical_orders_response.lock().await = Some(Value::Array(orders));

    *state.perp_clearinghouse_response.lock().await = if explicit_flat {
        let mut position = clearinghouse_position("BTC");
        position["assetPositions"][0]["position"]["szi"] = json!("0");
        Some(position)
    } else {
        None
    };

    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();

    if let Some(initial_mass) = initial_mass {
        let result = manager.reconcile_execution_mass_status(&initial_mass, &engine);
        assert!(result.unresolved_positions.is_empty());
        assert_eq!(
            cache
                .borrow()
                .positions_open(None, None, None, None, None)
                .len(),
            1,
        );
    }

    let result = manager.reconcile_execution_mass_status(&mass, &engine);
    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from("2")).unwrap();
    let positions = cache.positions(None, None, None, None, None);
    let retains_position = capped && cached && !explicit_flat;

    assert_eq!(positions.len(), usize::from(cached || !capped));
    assert_eq!(
        mass.lookback_start(),
        capped.then_some(UnixNanos::from(1_700_000_001_000_000_000)),
    );
    assert_eq!(mass.reports_complete(), !capped);
    assert!(result.unresolved_positions.is_empty());
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("0.10000"));

    for position in positions {
        assert_eq!(
            position.side,
            if retains_position {
                PositionSide::Long
            } else {
                PositionSide::Flat
            },
        );
        assert_eq!(
            position.quantity,
            if retains_position {
                Quantity::from("0.10000")
            } else {
                Quantity::zero(5)
            },
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_propagates_saturated_dex_discovery_error() {
    let state = TestServerState::default();
    *state.historical_orders_response.lock().await = Some(Value::Array(
        (0..2_000).map(|oid| historical_order("BTC", oid)).collect(),
    ));
    *state.perp_dexs_response.lock().await = Some(json!({"invalid": true}));

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let error = client
        .generate_mass_status(None)
        .await
        .expect_err("invalid perpDexs response must fail mass status");

    assert_eq!(
        error.to_string(),
        "failed to determine reconciliation dexes"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_lookback_filters_only_fills(
    #[values(false, true)] capped: bool,
) {
    // generate_mass_status applies the lookback only to fills. Open orders and
    // positions must always be returned in full so reconciliation has the
    // complete current state. A regression that applies the cutoff to other
    // report types would silently drop orders or positions and mask drift.
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([
        {
            "coin": "BTC", "side": "B", "limitPx": "95000.0", "sz": "0.001",
            "oid": 200_001_u64, "timestamp": 1_u64, "origSz": "0.001",
        },
    ]));
    let fills = json!([
        {
            "coin": "BTC", "px": "50000.0", "sz": "0.001", "side": "B",
            "time": 1_u64, "startPosition": "0",
            "dir": "Open Long", "closedPnl": "0", "hash": "0xaaaa",
            "oid": 200_001_u64, "crossed": true, "fee": "0.01", "tid": 1_u64,
            "feeToken": "USDC",
        },
    ]);
    let fill = fills[0].clone();

    let fill_count = if capped { 2_000 } else { 1 };
    *state.user_fills_response.lock().await = Some(Value::Array(vec![fill; fill_count]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    // Lookback of 1 minute: the seeded fill at time=1ms is far older than the
    // cutoff, so the fill must be filtered out while the open order survives.
    let mass = client
        .generate_mass_status(Some(1))
        .await
        .unwrap()
        .expect("mass status payload");

    assert_eq!(
        mass.order_reports().len(),
        1,
        "open orders must not be filtered by lookback",
    );
    assert!(
        mass.fill_reports().is_empty(),
        "old fills must be excluded from the lookback window",
    );
    assert_eq!(
        mass.lookback_start(),
        Some(UnixNanos::from(mass.ts_init.as_u64() - 60_000_000_000)),
    );
    assert_eq!(mass.reports_complete(), !capped);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_reconstructs_filled_order_for_retained_fill() {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.user_fills_response.lock().await = Some(json!([
        {
            "coin": "BTC", "px": "50000.0", "sz": "0.001", "side": "B",
            "time": 1_754_000_000_000_u64, "startPosition": "0",
            "dir": "Open Long", "closedPnl": "0", "hash": "0xbbbb",
            "oid": 200_002_u64, "crossed": true, "fee": "0.01", "tid": 2_u64,
            "feeToken": "USDC",
        },
        {
            "coin": "BTC", "px": "49940.0", "sz": "0.001", "side": "A",
            "time": 1_754_000_001_000_u64, "startPosition": "0.001",
            "dir": "Close Long", "closedPnl": "-0.06", "hash": "0xcccc",
            "oid": 200_003_u64, "crossed": true, "fee": "0.01", "tid": 3_u64,
            "feeToken": "USDC",
        }
    ]));
    *state.historical_orders_response.lock().await = Some(json!([
        {
            "order": {
                "coin": "BTC", "side": "B", "limitPx": "50000.0", "sz": "0",
                "oid": 200_002_u64, "timestamp": 1_754_000_000_000_u64,
                "origSz": "0.001", "reduceOnly": false, "orderType": "Limit",
                "tif": "Ioc", "cloid": "0x00000000000000000000000000000002"
            },
            "status": "filled",
            "statusTimestamp": 1_754_000_000_001_u64
        },
        {
            "order": {
                "coin": "BTC", "side": "B", "limitPx": "50000.0", "sz": "0.001",
                "oid": 200_002_u64, "timestamp": 1_754_000_000_000_u64,
                "origSz": "0.001", "reduceOnly": false, "orderType": "Limit",
                "tif": "Ioc", "cloid": "0x00000000000000000000000000000002"
            },
            "status": "open",
            "statusTimestamp": 1_754_000_000_000_u64
        },
        {
            "order": {
                "coin": "BTC", "side": "A", "limitPx": "49940.0", "sz": "0",
                "oid": 200_003_u64, "timestamp": 1_754_000_001_000_u64,
                "origSz": "0.001", "reduceOnly": true, "orderType": "Stop Market",
                "triggerPx": "0.0", "isTrigger": false,
                "tif": null, "cloid": "0x00000000000000000000000000000003"
            },
            "status": "filled",
            "statusTimestamp": 1_754_000_001_001_u64
        },
        {
            "order": {
                "coin": "BTC", "side": "A", "limitPx": "49940.0", "sz": "0.001",
                "oid": 200_003_u64, "timestamp": 1_754_000_001_000_u64,
                "origSz": "0.001", "reduceOnly": true, "orderType": "Stop Market",
                "triggerPx": "49950.0", "isTrigger": true,
                "tif": null, "cloid": "0x00000000000000000000000000000003"
            },
            "status": "open",
            "statusTimestamp": 1_754_000_001_000_u64
        }
    ]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let order_reports = mass.order_reports();
    let report = order_reports
        .get(&VenueOrderId::from("200002"))
        .expect("historical filled order report");

    let stop_report = order_reports
        .get(&VenueOrderId::from("200003"))
        .expect("historical stop order report");

    assert_eq!(order_reports.len(), 2);
    assert_eq!(mass.fill_reports().len(), 2);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("0.001"));
    assert_eq!(report.time_in_force, TimeInForce::Ioc);
    assert_eq!(report.price, Some(Price::from("50000.0")));
    assert_eq!(stop_report.order_status, OrderStatus::Filled);
    assert_eq!(stop_report.order_type, OrderType::StopMarket);
    assert_eq!(stop_report.trigger_price, Some(Price::from("49950.0")));
    assert_eq!(stop_report.trigger_type, Some(TriggerType::Default));
    assert_eq!(stop_report.price, None);

    client.disconnect().await.unwrap();
}

fn filled_limit_fixture() -> (Value, Value) {
    let mut fixture: Value =
        serde_json::from_str(include_str!("../../test_data/http_filled_limit.json")).unwrap();
    (fixture["history"].take(), fixture["fills"].take())
}

async fn filled_limit_mass_status(
    history: Value,
    fills: Value,
    lookback_mins: Option<u64>,
) -> (
    HyperliquidExecutionClient,
    Rc<RefCell<Cache>>,
    ExecutionMassStatus,
) {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.historical_orders_response.lock().await = Some(history);
    *state.user_fills_response.lock().await = Some(fills);
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(Vec::new());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    client.disconnect().await.unwrap();
    (client, cache, mass)
}

#[rstest]
#[case::terminal("terminal")]
#[case::working("working")]
#[case::repeated_trade("duplicate")]
#[case::mixed_case_cloid("mixed_case")]
#[case::repeated_trade_clamp("duplicate_clamp")]
#[case::repeated_trade_mixed_case("duplicate_mixed")]
#[case::repeated_trade_without_cloid("duplicate_omitted")]
#[case::canceled_remainder("remainder")]
#[case::reduce_only_remainder("reduce_only_remainder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_replays_filled_limit_once(
    #[case] scenario: &str,
    #[values(false, true)] capped: bool,
) {
    let (mut history, mut fills) = filled_limit_fixture();

    match scenario {
        "terminal" => {}
        "working" => {
            let mut working = history[0].clone();
            history[0]["order"]["limitPx"] = json!("49999.0");
            working["status"] = json!("open");
            working["order"]["sz"] = working["order"]["origSz"].clone();
            history.as_array_mut().unwrap().push(working);
        }
        "duplicate" => fills = json!([fills[0], fills[0]]),
        "duplicate_omitted" => {
            fills = json!([fills[0], fills[0]]);
            fills[0]["cloid"] = Value::Null;
        }
        "duplicate_clamp" => {
            history[0]["order"]["origSz"] = json!("0.00056");
            fills = json!([fills[0], fills[0]]);
        }
        "mixed_case" | "duplicate_mixed" => {
            history[0]["order"]["cloid"] = json!("0x000000000000000000000000000000ab");
            fills[0]["cloid"] = json!("0x000000000000000000000000000000AB");

            if scenario == "duplicate_mixed" {
                fills = json!([fills[0], fills[0]]);
                fills[1]["cloid"] = history[0]["order"]["cloid"].clone();
            }
        }
        "remainder" | "reduce_only_remainder" => {
            history[0]["order"]["origSz"] = json!("0.00056");
            history[0]["order"]["sz"] = json!("0.00028");
            history[0]["order"]["reduceOnly"] = json!(scenario == "reduce_only_remainder");
        }
        _ => unreachable!(),
    }

    if capped {
        let retained = history.as_array().unwrap().len();
        let template = historical_order("BTC", 0);
        pad_to_venue_cap(&mut history, &template, &["order", "oid"]);
        history.as_array_mut().unwrap().rotate_left(retained);
    }

    let (client, cache, mass) = filled_limit_mass_status(history, fills, None).await;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();

    let venue_order_id = VenueOrderId::from("200004");
    let report = &mass.order_reports()[&venue_order_id];

    let positions = || {
        cache
            .borrow()
            .positions(None, None, None, None, None)
            .iter()
            .map(|p| {
                (
                    p.id,
                    p.quantity,
                    p.avg_px_open,
                    p.events.len(),
                    p.commissions(),
                )
            })
            .collect::<Vec<_>>()
    };

    let first = manager
        .try_reconcile_execution_mass_status(&mass, &engine)
        .unwrap();
    let initial_positions = positions();
    let replay = manager
        .try_reconcile_execution_mass_status(&mass, &engine)
        .unwrap();
    let mut engine = engine.into_inner();
    let fresh = engine
        .generate_mass_status(&mass.client_id, None)
        .await
        .unwrap()
        .unwrap();
    let refreshed = manager
        .try_reconcile_execution_mass_status(&fresh, &RefCell::new(engine))
        .unwrap();

    assert_eq!(mass.reports_complete(), !capped);
    assert_eq!(first.external_orders.len(), 1);
    assert!(replay.external_orders.is_empty());
    assert!(replay.events.is_empty());
    assert!(refreshed.external_orders.is_empty());
    assert!(refreshed.events.is_empty());
    assert!(refreshed.unresolved_positions.is_empty());
    assert_eq!(
        initial_positions.len(),
        usize::from(!capped && scenario == "remainder")
    );
    assert_eq!(positions(), initial_positions);
    assert_eq!(report.price, Some(Price::from("50000.0")));
    assert_eq!(report.avg_px, None);
    assert_eq!(mass.fill_reports()[&venue_order_id].len(), 1);
    let cache = cache.borrow();
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    let order = cache
        .order(cache.client_order_id(&venue_order_id).unwrap())
        .unwrap();
    assert_eq!(order.order_type(), OrderType::Limit);
    let remainder = matches!(scenario, "remainder" | "reduce_only_remainder");
    let status = if remainder {
        OrderStatus::Canceled
    } else {
        OrderStatus::Filled
    };

    assert_eq!(report.order_status, status);
    assert_eq!(order.status(), status);
    assert_eq!(
        order.quantity(),
        Quantity::from(if remainder { "0.00056" } else { "0.00028" })
    );
    assert_eq!(order.price(), Some(Price::from("50000.0")));
    assert_eq!(order.filled_qty(), Quantity::from("0.00028"));
    assert_eq!(order.avg_px(), Some(dec!(50001)));

    let [
        OrderEventAny::Initialized(init),
        OrderEventAny::Accepted(_),
        OrderEventAny::Filled(fill),
        rest @ ..,
    ] = order.events_ref()
    else {
        panic!("Expected a single limit order and fill");
    };

    assert_eq!(init.price, Some(Price::from("50000.0")));
    assert_eq!(init.time_in_force, TimeInForce::Ioc);
    assert_eq!(init.reduce_only, scenario != "remainder");

    if remainder {
        assert!(matches!(rest, [OrderEventAny::Canceled(_)]));
    } else {
        assert!(rest.is_empty());
    }

    assert_eq!(fill.venue_order_id, venue_order_id);
    assert_eq!(
        fill.trade_id,
        TradeId::from("54e5b6bbee83a181-0000000000030d44")
    );
    assert_eq!(fill.last_qty, Quantity::from("0.00028"));
    assert_eq!(fill.last_px, Price::from("50001.0"));
    assert_eq!(fill.commission, Some(Money::from("0.0063 USDC")));
}

#[rstest]
#[case::shortfall("shortfall")]
#[case::overfill("overfill")]
#[case::repeated_trade("duplicate")]
#[case::conflicting_fee("fee")]
#[case::zero_execution_price("execution_price")]
#[case::wrong_side("side")]
#[case::wrong_id("cloid")]
#[case::conflicting_ids("conflict")]
#[case::zero("zero")]
#[case::unrepresentable("overflow")]
#[case::rounded("rounded")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_does_not_infer_trades_from_limit(#[case] mutation: &str) {
    let (mut history, mut fills) = filled_limit_fixture();
    let order = &mut history[0]["order"];
    order["reduceOnly"] = json!(false);

    match mutation {
        "shortfall" | "duplicate" => order["origSz"] = json!("0.00056"),
        "overfill" => {
            order["reduceOnly"] = json!(true);
            order["origSz"] = json!("0.00024");
            order["sz"] = json!("0.00012");
        }
        "fee" => {}
        "execution_price" => fills[0]["px"] = json!("0"),
        "side" => order["side"] = json!("B"),
        "conflict" => {
            order["cloid"] = Value::Null;
            order["origSz"] = json!("0.00056");
        }
        "cloid" => order["cloid"] = json!("0x00000000000000000000000000000005"),
        "zero" => order["limitPx"] = json!("0"),
        "overflow" => order["limitPx"] = json!("7000000000000000000000000"),
        "rounded" => order["limitPx"] = json!("50000.00000001"),
        _ => unreachable!(),
    }

    let two_fills = matches!(mutation, "duplicate" | "conflict" | "fee");
    if two_fills {
        let mut fill = fills[0].clone();
        if mutation == "conflict" {
            fill["cloid"] = json!("0x00000000000000000000000000000005");
            fill["startPosition"] = json!("0.00056");
            fill["tid"] = json!(5);
        } else if mutation == "fee" {
            fill["fee"] = json!("0.003");
        }

        fills.as_array_mut().unwrap().push(fill);
    }

    let (_client, cache, mass) = filled_limit_mass_status(history, fills, None).await;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.reconcile_execution_mass_status(&mass);

    let venue_order_id = VenueOrderId::from("200004");
    assert_eq!(mass.order_reports()[&venue_order_id].price, None);
    assert_eq!(
        mass.fill_reports()[&venue_order_id].len(),
        1 + usize::from(two_fills)
    );
    assert_eq!(
        cache
            .borrow()
            .orders_total_count(None, None, None, None, None),
        0
    );
    assert_eq!(
        mass.reports_complete(),
        !matches!(mutation, "zero" | "overflow" | "rounded")
    );
}

#[rstest]
#[case::full("Limit", None, OrderType::Limit, Some("50000.0"))]
#[case::partial("Limit", Some(60), OrderType::Limit, None)]
#[case::remainder("remainder", None, OrderType::Limit, Some("50000.0"))]
#[case::partial_remainder("remainder", Some(60), OrderType::Limit, None)]
#[case::inconsistent_remainder("inconsistent", Some(60), OrderType::Limit, None)]
#[case::market("Market", None, OrderType::Market, None)]
#[case::triggered("Stop Limit", None, OrderType::Market, None)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_prices_only_fully_covered_limits(
    #[case] label: &str,
    #[case] lookback_mins: Option<u64>,
    #[case] expected_type: OrderType,
    #[case] expected_price: Option<&str>,
) {
    let (mut history, mut fills) = filled_limit_fixture();
    match label {
        "remainder" => history[0]["order"]["sz"] = json!("0.00072"),
        "inconsistent" => history[0]["order"]["sz"] = json!("0.00088"),
        _ => history[0]["order"]["orderType"] = json!(label),
    }

    history[0]["order"]["origSz"] = json!("0.001");
    let mut latest = fills[0].clone();
    latest["time"] = json!(get_atomic_clock_realtime().get_time_ms());
    latest["startPosition"] = json!("0.00012");
    latest["sz"] = json!("0.00012");
    latest["tid"] = json!(5);
    fills[0]["sz"] = json!("0.00016");
    fills.as_array_mut().unwrap().push(latest);

    let (_, _, mass) = filled_limit_mass_status(history, fills, lookback_mins).await;
    let oid = VenueOrderId::from("200004");
    let report = &mass.order_reports()[&oid];

    assert_eq!(
        mass.fill_reports()[&oid].len(),
        if lookback_mins.is_some() { 1 } else { 2 }
    );

    let expected_qty = if matches!(label, "remainder" | "inconsistent") && lookback_mins.is_some() {
        "0.00012"
    } else {
        "0.00028"
    };

    assert_eq!(report.filled_qty, Quantity::from(expected_qty));
    assert_eq!(report.order_type, expected_type);
    assert_eq!(report.price, expected_price.map(Price::from));
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_leaves_cached_filled_limit_unpriced(
    #[values(false, true)] indexed: bool,
) {
    let state = query_recovery_state().await;

    let order = if indexed {
        query_recovery_order()
    } else {
        query_recovery_submitted_order()
    };

    let id = order.client_order_id();
    let cloid = Cloid::from_client_order_id(id).to_hex();
    let mut history = historical_order("BTC", 900_029);
    history["order"]["origSz"] = json!("0.001");
    history["order"]["limitPx"] = json!("93000");
    history["order"]["cloid"] = json!(cloid);
    *state.historical_orders_response.lock().await = Some(json!([history]));
    let (mut client, _rx, cache) = create_test_execution_client(start_mock_server(state).await);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    add_test_perp_instrument_to_cache(&cache);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    let oid = VenueOrderId::from("900029");

    if indexed {
        cache
            .borrow_mut()
            .add_venue_order_id(&id, &oid, false)
            .unwrap();
    }

    client.connect().await.unwrap();
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();
    let report = &mass.order_reports()[&oid];

    assert_eq!(
        report.client_order_id,
        Some(if indexed {
            ClientOrderId::from(cloid)
        } else {
            id
        })
    );
    assert_eq!(report.price, None);
    assert_eq!(mass.fill_reports()[&oid].len(), 2);
}

// A reduce-only stop sized 0.002 that closed a 0.0015 position: the venue reports it `filled`
// with nothing remaining, while its two fills total only 0.0015
fn capped_stop_fill(sz: &str, time_ms: u64, tid: u64) -> Value {
    json!({
        "coin": "BTC", "px": "49900.0", "sz": sz, "side": "A",
        "time": time_ms, "startPosition": "0.0015",
        "dir": "Close Long", "closedPnl": "-0.05", "hash": "0xdddd",
        "oid": 200_004_u64, "crossed": true, "fee": "0.01", "tid": tid,
        "feeToken": "USDC",
    })
}

fn capped_stop_history(status: &str, sz: &str, reduce_only: bool) -> Value {
    json!([
        {
            "order": {
                "coin": "BTC", "side": "A", "limitPx": "49400.0", "sz": sz,
                "oid": 200_004_u64, "timestamp": 1_754_000_001_000_u64,
                "origSz": "0.002", "reduceOnly": reduce_only, "orderType": "Stop Market",
                "triggerPx": "0.0", "isTrigger": false, "triggerCondition": "Triggered",
                "tif": "Gtc", "cloid": "0x00000000000000000000000000000004"
            },
            "status": status,
            "statusTimestamp": 1_754_000_001_000_u64
        },
        {
            "order": {
                "coin": "BTC", "side": "A", "limitPx": "49500.0", "sz": "0.002",
                "oid": 200_004_u64, "timestamp": 1_754_000_000_000_u64,
                "origSz": "0.002", "reduceOnly": reduce_only, "orderType": "Stop Market",
                "triggerPx": "49950.0", "isTrigger": true,
                "triggerCondition": "Price below 49950",
                "tif": null, "cloid": "0x00000000000000000000000000000004"
            },
            "status": "open",
            "statusTimestamp": 1_754_000_000_000_u64
        }
    ])
}

fn pad_to_venue_cap(rows: &mut Value, template: &Value, oid_key: &[&str]) {
    // The venue returns at most 2,000 rows per history endpoint; a full page may be truncated
    let rows = rows.as_array_mut().unwrap();
    while rows.len() < 2_000 {
        let mut row = template.clone();
        let mut target = &mut row;
        for key in &oid_key[..oid_key.len() - 1] {
            target = &mut target[*key];
        }

        target[oid_key[oid_key.len() - 1]] = json!(300_000_u64 + rows.len() as u64);
        rows.push(row);
    }
}

async fn capped_stop_report(
    history: Value,
    fills: Value,
    lookback_mins: Option<u64>,
) -> OrderStatusReport {
    capped_stop_mass_status(history, fills, lookback_mins)
        .await
        .unwrap()
        .order_reports()
        .get(&VenueOrderId::from("200004"))
        .cloned()
        .expect("historical stop report")
}

async fn capped_stop_mass_status(
    history: Value,
    fills: Value,
    lookback_mins: Option<u64>,
) -> anyhow::Result<ExecutionMassStatus> {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.user_fills_response.lock().await = Some(fills);
    *state.historical_orders_response.lock().await = Some(history);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client.generate_mass_status(lookback_mins).await;
    client.disconnect().await.unwrap();
    Ok(mass?.expect("mass status payload"))
}

#[rstest]
#[case::complete_history(None, false, false, false, "0.0015")]
#[case::fills_split_by_lookback(Some(60), false, false, false, "0.0015")]
#[case::history_at_venue_cap(None, true, false, false, "0.0015")]
#[case::fills_at_venue_cap(None, false, true, false, "0.002")]
#[case::fills_parse_incomplete(None, false, false, true, "0.002")]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_clamps_reduce_only_filled_report_to_fills(
    #[case] lookback_mins: Option<u64>,
    #[case] history_at_cap: bool,
    #[case] fills_at_cap: bool,
    #[case] fills_incomplete: bool,
    #[case] expected_qty: &str,
) {
    let recent_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        - 60_000;
    // With a lookback window only the recent fill is replayed; the total still covers both
    let mut fills = json!([
        capped_stop_fill("0.001", 1_754_000_001_000, 4),
        capped_stop_fill("0.0005", recent_ms, 5),
    ]);
    let mut history = capped_stop_history("filled", "0.0", true);
    if history_at_cap {
        let template = history[1].clone();
        pad_to_venue_cap(&mut history, &template, &["order", "oid"]);
    }

    if fills_at_cap {
        let template = fills[0].clone();
        pad_to_venue_cap(&mut fills, &template, &["oid"]);
    }

    if fills_incomplete {
        let mut unusable_fill = capped_stop_fill("0.0005", recent_ms, 6);
        unusable_fill["coin"] = json!("NOCOIN");
        fills.as_array_mut().unwrap().push(unusable_fill);
    }

    let report = capped_stop_report(history, fills, lookback_mins).await;

    // Without a complete fill history the venue size is kept, since fills may be missing
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.quantity, Quantity::from(expected_qty));
    assert_eq!(report.filled_qty, Quantity::from(expected_qty));
}

#[rstest]
#[case::canceled_order("canceled", "0.0005", true, false, "0.001", "0.001")]
#[case::canceled_with_incomplete_fills("canceled", "0.0005", true, true, "0.001", "0.001")]
#[case::fills_cover_filled_qty("filled", "0.0", true, false, "0.0025", "0.002")]
#[case::not_reduce_only("filled", "0.0", false, false, "0.0015", "0.002")]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_filled_qty_by_status(
    #[case] status: &str,
    #[case] sz: &str,
    #[case] reduce_only: bool,
    #[case] fills_incomplete: bool,
    #[case] fill_total: &str,
    #[case] expected_filled: &str,
) {
    let history = capped_stop_history(status, sz, reduce_only);
    let mut fills = vec![capped_stop_fill(fill_total, 1_754_000_001_000, 4)];

    if fills_incomplete {
        let mut unusable = capped_stop_fill("0.0005", 1_754_000_001_100, 5);
        unusable["coin"] = json!("NOCOIN");
        fills.push(unusable);
    }

    let report = capped_stop_report(history, json!(fills), None).await;

    assert_eq!(report.quantity, Quantity::from("0.002"));
    assert_eq!(report.filled_qty, Quantity::from(expected_filled));
}

#[rstest]
#[case::active(user_fill("BTC", 200_004))]
#[case::settlement(settlement_fill("#200", 200_005, "7", "1"))]
#[tokio::test]
async fn test_generate_mass_status_requires_retained_commission(#[case] mut fill: Value) {
    let state = TestServerState::default();
    let mut active = frontend_order("BTC", 200_004);
    active["origSz"] = json!("0.2");
    *state.frontend_open_orders_response.lock().await = Some(json!([active]));
    fill["feeToken"] = json!("UNKNOWN_FEE_TOKEN");
    let oid = fill["oid"].as_u64().unwrap();
    *state.user_fills_response.lock().await = Some(json!([fill]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let excluded = client.generate_mass_status(Some(1)).await.unwrap().unwrap();
    let retained = client.generate_mass_status(None).await;
    client.disconnect().await.unwrap();

    assert!(!excluded.reports_complete());
    assert!(excluded.lookback_start().is_some());
    assert!(excluded.fill_reports().is_empty());
    assert!(excluded.position_settlements().is_empty());
    assert_eq!(excluded.order_reports().len(), 1);
    let report = &excluded.order_reports()[&VenueOrderId::from("200004")];
    assert_eq!(report.quantity, Quantity::from("0.20000"));
    assert_eq!(report.filled_qty, Quantity::from("0.10000"));
    let error = format!("{:#}", retained.unwrap_err());
    assert!(error.contains(&format!("venue order {oid}")));
    assert!(error.contains("Unknown fee token"));
}

#[rstest]
#[case::direct(1, false)]
#[case::sibling(0, false)]
#[case::malformed_before_sibling(0, true)]
#[tokio::test]
async fn test_generate_mass_status_requires_submitted_order_commission(
    #[case] cloid_index: usize,
    #[case] malformed_first: bool,
) {
    let state = query_recovery_state().await;
    let order = query_recovery_submitted_order();
    let cloid = Cloid::from_client_order_id(order.client_order_id()).to_hex();
    let mut fills = query_recovery_fills();
    fills[cloid_index]["cloid"] = json!(cloid);
    let mut invalid = fills.clone();
    invalid[1]["fee"] = json!("100000000000000");

    if malformed_first {
        let mut malformed = user_fill("BTC", 900_029);
        malformed["cloid"] = json!("");
        invalid.as_array_mut().unwrap().insert(0, malformed);
    }

    *state.user_fills_response.lock().await = Some(invalid);
    let (mut client, _rx, _cache, _engine) = query_recovery_client(state.clone(), order).await;
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = client.generate_mass_status(None).await;
    let direct = client.generate_fill_reports(cmd.clone()).await;
    *state.user_fills_response.lock().await = Some(fills);
    let recovered = client.generate_fill_reports(cmd).await.unwrap();
    client.disconnect().await.unwrap();

    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("venue order 900029"));
    assert!(error.contains("Failed to create commission from fee"));
    assert!(format!("{:#}", direct.unwrap_err()).contains("Fill snapshot incomplete"));
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[0].commission, Money::from("0.010 USDC"));
    assert_eq!(recovered[1].commission, Money::from("-0.002 USDC"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_requires_commission_at_history_cap(
    #[values(false, true)] conflicting_cloid: bool,
) {
    let mut history = json!([historical_order("BTC", 900_029)]);
    pad_to_venue_cap(&mut history, &historical_order("BTC", 0), &["order", "oid"]);
    let mut fills = query_recovery_fills();

    if conflicting_cloid {
        history[0]["order"]["cloid"] = json!("0x00000000000000000000000000000004");
        fills[1]["cloid"] = json!("0x00000000000000000000000000000005");
    }

    fills[1]["fee"] = json!("100000000000000");

    let error = capped_stop_mass_status(history, fills, None)
        .await
        .unwrap_err();

    let error = format!("{error:#}");
    assert!(error.contains("venue order 900029"));
    assert!(error.contains("Failed to create commission from fee"));
}

#[rstest]
#[case::required(
    200_004,
    "100000000000000",
    "USDC",
    Some("Failed to create commission from fee")
)]
#[case::required_unknown_currency(200_004, "0.01", "UNKNOWN_FEE_TOKEN", Some("Unknown fee token"))]
#[case::unrelated(200_005, "100000000000000", "USDC", None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_rejects_bad_commission_for_canceled_reduce_only_order(
    #[case] bad_fill_oid: u64,
    #[case] fee: &str,
    #[case] fee_token: &str,
    #[case] expected_error: Option<&str>,
) {
    let history = capped_stop_history("canceled", "0.0005", true);
    let mut invalid = capped_stop_fill("0.0005", 1_754_000_001_100, 5);
    invalid["oid"] = json!(bad_fill_oid);
    invalid["fee"] = json!(fee);
    invalid["feeToken"] = json!(fee_token);
    let result = capped_stop_mass_status(
        history,
        json!([capped_stop_fill("0.001", 1_754_000_001_000, 4), invalid]),
        None,
    )
    .await;

    if let Some(expected_error) = expected_error {
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("venue order 200004"));
        assert!(error.contains(expected_error));
    } else {
        let mass = result.unwrap();
        let report = &mass.order_reports()[&VenueOrderId::from("200004")];
        assert!(!mass.reports_complete());
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, Quantity::from("0.001"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_generate_mass_status_uses_instruments_before_connect() {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order("BTC", 101)]));
    *state.user_fills_response.lock().await = Some(json!([user_fill("BTC", 101)]));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    let orders = mass.order_reports();
    let fills = mass.fill_reports();
    let positions = mass.position_reports();
    let venue_order_id = VenueOrderId::from("101");

    assert!(!client.is_connected());
    assert!(mass.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[&venue_order_id].instrument_id, instrument_id);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&venue_order_id].len(), 1);
    assert_eq!(fills[&venue_order_id][0].instrument_id, instrument_id);
    assert_eq!(fills[&venue_order_id][0].last_px.precision, 2);
    assert_eq!(fills[&venue_order_id][0].last_qty.precision, 5);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[&instrument_id].len(), 1);
    assert_eq!(positions[&instrument_id][0].instrument_id, instrument_id);
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::unbounded(None)]
#[case::bounded(Some(60_u64))]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_clean_empty_snapshot_is_authoritative(
    #[case] lookback_mins: Option<u64>,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let before = nautilus_core::time::get_atomic_clock_realtime()
        .get_time_ns()
        .as_u64();
    let mass = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .expect("mass status payload");
    let after = nautilus_core::time::get_atomic_clock_realtime()
        .get_time_ns()
        .as_u64();

    assert!(mass.order_reports().is_empty());
    assert!(mass.fill_reports().is_empty());
    assert!(mass.position_reports().is_empty());
    assert!(
        mass.reports_complete(),
        "a fully decoded empty snapshot is authoritative",
    );

    match lookback_mins {
        None => assert!(
            mass.lookback_start().is_none(),
            "no lookback requested, no report window",
        ),
        Some(mins) => {
            let lookback_ns = mins * 60 * 1_000_000_000;
            let lookback_start = mass
                .lookback_start()
                .expect("report window must follow the requested lookback")
                .as_u64();
            assert!(lookback_start >= before - lookback_ns);
            assert!(lookback_start <= after - lookback_ns);
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_marks_unusable_fill_row_incomplete() {
    // Isolates the fill-sweep completeness wire: below-cap fills, everything
    // else clean, one fill row unresolvable
    let state = TestServerState::default();
    *state.user_fills_response.lock().await = Some(json!([
        user_fill("BTC", 220_001),
        user_fill("NOCOIN", 220_002),
    ]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");

    assert!(
        mass.fill_reports()
            .contains_key(&VenueOrderId::from("220001")),
        "the decodable fill is preserved",
    );
    assert!(
        !mass.reports_complete(),
        "an unresolvable fill row must mark the snapshot incomplete",
    );
    assert_eq!(mass.lookback_start(), None);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_ignores_historical_rows_without_retained_fills() {
    // Terminal history contributes order reports only for retained fills
    let state = TestServerState::default();
    *state.historical_orders_response.lock().await =
        Some(json!([historical_order("NOCOIN", 230_002),]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");

    assert!(mass.order_reports().is_empty());
    assert!(mass.fill_reports().is_empty());
    assert!(mass.position_reports().is_empty());
    assert!(
        mass.reports_complete(),
        "unconsumed historical rows are not snapshot coverage",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::unresolved(frontend_order("NOCOIN", 200_002))]
#[case::undecodable(json!({"coin": "BTC", "oid": 200_002}))]
#[case::unidentified(json!({"oid": 200_002}))]
#[case::unmappable({
    let mut order = frontend_order("BTC", 200_002);
    order["sz"] = json!("0.2");
    order
})]
#[tokio::test]
async fn test_generate_mass_status_rejects_unusable_rest_order(
    #[case] invalid: Value,
    #[values(false, true)] capped: bool,
) {
    let state = if capped {
        capped_builder_snapshot_state().await
    } else {
        TestServerState::default()
    };

    *state.frontend_open_orders_response.lock().await =
        Some(json!([frontend_order("BTC", 200_001), invalid]));
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(Vec::new());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let result = client.generate_mass_status(Some(1)).await;
    client.disconnect().await.unwrap();

    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "failed to generate order status reports");
    assert!(format!("{error:#}").contains("Open-order snapshot incomplete"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_skips_excluded_open_order_before_decoding() {
    let state = TestServerState::default();
    let mut excluded = frontend_order("#200", 200_002);
    excluded["sz"] = json!("not-a-decimal");
    *state.frontend_open_orders_response.lock().await =
        Some(json!([frontend_order("BTC", 200_001), excluded]));
    let mut history = historical_order("#200", 200_002);
    history["status"] = json!("open");
    history["order"]["sz"] = json!("0.2");
    *state.historical_orders_response.lock().await =
        Some(json!([history, historical_order("", 200_003)]));
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Perp];
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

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

    let periodic = client.generate_order_status_reports(&cmd).await;
    let startup = client.generate_mass_status(None).await;
    client.disconnect().await.unwrap();

    assert!(format!("{:#}", periodic.unwrap_err()).contains("Open-order snapshot incomplete"));
    let mass = startup.unwrap().unwrap();
    assert!(mass.reports_complete());
    assert_eq!(mass.order_reports().len(), 1);
    let report = &mass.order_reports()[&VenueOrderId::from("200001")];
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.quantity, Quantity::from("0.10000"));
}

#[rstest]
#[case::snapshot(false, "Open-order snapshot incomplete: unidentified coin")]
#[case::history(true, "unusable active order 200002: unidentified coin")]
#[tokio::test]
async fn test_generate_mass_status_rejects_unidentified_product(
    #[case] history: bool,
    #[case] message: &str,
) {
    let state = TestServerState::default();

    if history {
        let mut row = historical_order("", 200_002);
        row["status"] = json!("open");
        row["order"]["sz"] = json!("0.1");
        *state.historical_orders_response.lock().await = Some(json!([row]));
    } else {
        *state.frontend_open_orders_response.lock().await =
            Some(json!([frontend_order("", 200_002)]));
    }

    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Outcome];
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let result = client.generate_mass_status(None).await;
    client.disconnect().await.unwrap();

    assert!(format!("{:#}", result.unwrap_err()).contains(message));
}

#[rstest]
#[case::active_only(historical_order("NOCOIN", 230_002), "open", false)]
#[case::with_retained_fill(historical_order("NOCOIN", 230_002), "triggered", true)]
#[case::invalid_size({
    let mut row = historical_order("BTC", 230_002);
    row["order"]["origSz"] = json!("0.05");
    row
}, "open", false)]
#[case::invalid_time({
    let mut row = historical_order("BTC", 230_002);
    row["statusTimestamp"] = json!(u64::MAX);
    row
}, "open", false)]
#[tokio::test]
async fn test_generate_mass_status_rejects_unusable_active_history(
    #[case] mut active: Value,
    #[case] status: &str,
    #[case] retained: bool,
) {
    active["status"] = json!(status);
    active["order"]["sz"] = json!("0.1");
    let history = json!([active, historical_order("BTC", 230_001)]);

    let fills = if retained {
        json!([user_fill("BTC", 230_001)])
    } else {
        json!([])
    };

    let error = capped_stop_mass_status(history, fills, None)
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("unusable active order 230002"));
}

#[rstest]
#[case::terminal({
    let mut earlier = historical_order("NOCOIN", 210_002);
    earlier["status"] = json!("open");
    json!([historical_order("NOCOIN", 210_002), earlier])
})]
#[case::triggered({
    let mut history = capped_stop_history("triggered", "0.002", true);
    history[1]["order"]["origSz"] = json!("0.001");
    history
})]
#[case::triggered_at_open({
    let mut history = capped_stop_history("triggered", "0.002", true);
    history[1]["order"]["origSz"] = json!("0.001");
    history[1]["statusTimestamp"] = history[0]["statusTimestamp"].clone();
    history
})]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_marks_unusable_historical_row_incomplete(
    #[case] mut history: Value,
) {
    let state = TestServerState::default();
    history
        .as_array_mut()
        .unwrap()
        .push(historical_order("BTC", 210_001));
    *state.user_fills_response.lock().await = Some(json!([user_fill("BTC", 210_001)]));
    *state.historical_orders_response.lock().await = Some(history);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");

    let oid = VenueOrderId::from("210001");
    let orders = mass.order_reports();
    let fills = mass.fill_reports();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[&oid].order_status, OrderStatus::Filled);
    assert_eq!(orders[&oid].filled_qty, Quantity::from("0.10000"));
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&oid].len(), 1);
    assert_eq!(fills[&oid][0].last_qty, Quantity::from("0.10000"));
    assert_eq!(fills[&oid][0].commission, Money::from("0.01 USDC"));
    assert!(
        !mass.reports_complete(),
        "an unusable historical row must mark the snapshot incomplete",
    );
    assert_eq!(mass.lookback_start(), None);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::external_only(&[("EXTERNAL", "5", "0.4", "3 USDC", "0 USDC")], "5", "1", "0")]
#[case::strategy_only(&[("Strategy-001", "2", "0.6", "0.8 USDC", "0 USDC")], "2", "1", "0")]
#[case::mixed(&[("EXTERNAL", "5", "0.4", "3 USDC", "0 USDC"), ("Strategy-001", "2", "0.6", "0.8 USDC", "0 USDC")], "7", "1", "0")]
#[case::mixed_loser(&[("EXTERNAL", "5", "0.4", "-2 USDC", "0 USDC"), ("Strategy-001", "2", "0.6", "-1.2 USDC", "0 USDC")], "7", "0", "0")]
#[case::mixed_fee(&[("EXTERNAL", "5", "0.4", "2.95 USDC", "0.05 USDC"), ("Strategy-001", "2", "0.6", "0.78 USDC", "0.02 USDC")], "7", "1", "0.07")]
#[case::offsetting(&[("EXTERNAL", "100", "0.4", "59 USDC", "1 USDC"), ("Strategy-001", "-25", "0.6", "-10.25 USDC", "0.25 USDC")], "75", "1", "1.25")]
#[tokio::test]
async fn test_settlement_fill_closes_all_owners(
    #[case] holdings: &[(&str, &str, &str, &str, &str)],
    #[case] settlement_qty: &str,
    #[case] settlement_price: &str,
    #[case] settlement_fee: &str,
    #[values(false, true)] startup: bool,
    #[values(false, true)] http_tid: bool,
    #[values(0, 900_001)] ws_tid: u64,
) {
    let meta = serde_json::from_value(load_json("http_outcome_meta.json")).unwrap();
    let defs = parse_outcome_instruments(&meta).unwrap();
    let instrument = create_instrument_from_def(&defs[0], UnixNanos::default()).unwrap();
    let id = instrument.id();
    let account_id = AccountId::from("HYPERLIQUID-001");
    let other_account_id = AccountId::from("HYPERLIQUID-002");
    let other_position_id = PositionId::from("OTHER-POSITION");
    let mut settlement = settlement_fill("#10", 900_001, settlement_qty, settlement_price);
    settlement["fee"] = json!(settlement_fee);
    if !http_tid {
        settlement.as_object_mut().unwrap().remove("tid");
    }

    settlement["time"] = json!(instrument.expiration_ns().unwrap().as_u64() / 1_000_000 + 1);
    let state = TestServerState::default();
    *state.user_fills_response.lock().await = Some(json!([settlement.clone()]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, account_id);
    add_test_account_to_cache(&cache, other_account_id);
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    client.on_instrument(instrument.clone());

    let holdings_by_account = holdings
        .iter()
        .map(|&(owner, qty, price, ..)| {
            let position_id = PositionId::new(format!("{id}-{owner}"));
            (account_id, position_id, owner, qty, price)
        })
        .chain([(
            other_account_id,
            other_position_id,
            "EXTERNAL",
            "11",
            "0.25",
        )]);

    for (account_id, position_id, owner, qty, price) in holdings_by_account {
        let (side, qty) = qty
            .strip_prefix('-')
            .map_or((OrderSide::Buy, qty), |qty| (OrderSide::Sell, qty));
        let fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from(owner))
            .instrument_id(id)
            .account_id(account_id)
            .client_order_id(ClientOrderId::new(format!("O-{owner}-{account_id}")))
            .trade_id(TradeId::new(format!("T-{owner}-{account_id}")))
            .position_id(position_id)
            .order_side(side)
            .last_qty(Quantity::from(qty))
            .last_px(Price::from(price))
            .currency(instrument.quote_currency())
            .build();
        let position = Position::new(&instrument, fill);
        cache
            .borrow_mut()
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
    }

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine
        .register_external_order_claims(StrategyId::from("Strategy-001"), &HashSet::from([id]))
        .unwrap();

    let command = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(id))
        .build()
        .unwrap();
    let reports = client.generate_fill_reports(command.clone()).await.unwrap();

    let [report] = reports.as_slice() else {
        panic!("Expected one settlement report, was {reports:?}");
    };

    assert!(report.is_settlement);
    assert_eq!(report.account_id, account_id);
    assert_eq!(report.last_qty, Quantity::from(settlement_qty));
    assert_eq!(report.last_px, Price::from(settlement_price));
    assert_eq!(
        report.commission,
        Money::from(format!("{settlement_fee} USDC").as_str())
    );
    assert_eq!(report.client_order_id, None);

    settlement["sz"] = json!(format!("{settlement_qty}.0"));
    settlement["px"] = json!(format!("{settlement_price}.000"));
    settlement["startPosition"] = json!(format!("{settlement_qty}.00"));
    settlement["tid"] = json!(ws_tid);
    let ws_fill: WsFillData = serde_json::from_value(settlement).unwrap();
    let ws_report =
        parse_ws_fill_report(&ws_fill, &instrument, account_id, report.ts_init).unwrap();
    assert!(ws_report.is_settlement);
    assert_eq!(ws_report.trade_id, report.trade_id);

    let received = Rc::new(RefCell::new(Vec::<PositionEvent>::new()));

    let handler = TypedHandler::from({
        let received = received.clone();
        move |event: &PositionEvent| received.borrow_mut().push(event.clone())
    });

    msgbus::subscribe_position_events("events.position.*".into(), handler.clone(), None);

    let replayed = client.generate_fill_reports(command).await.unwrap();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].trade_id, report.trade_id);

    let engine = RefCell::new(engine);

    assert!(!position_settlement_applied(&cache.borrow(), report));
    let mut mismatched = report.clone();
    mismatched.last_qty = report.last_qty.checked_add(Quantity::from("1")).unwrap();
    assert!(!engine.borrow().reconcile_position_settlement(&mismatched));
    assert!(received.borrow().is_empty());
    assert_eq!(
        cache
            .borrow()
            .positions_open_count(None, Some(&id), None, Some(&account_id), None),
        holdings.len(),
    );

    if startup {
        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        assert_eq!(mass.position_settlements().len(), 1);
        assert_eq!(mass.position_settlements()[0].trade_id, report.trade_id);
        assert!(mass.fill_reports().is_empty());
        assert!(!mass.order_reports().contains_key(&report.venue_order_id));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(result.unresolved_positions.is_empty());
    } else {
        engine.borrow_mut().reconcile_fill_report(report);
    }

    engine.borrow_mut().reconcile_fill_report(&replayed[0]);
    engine.borrow_mut().reconcile_fill_report(&ws_report);
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let cache = cache.borrow();
    let events = received.borrow();
    assert!(position_settlement_applied(&cache, report));
    assert!(!position_settlement_applied(&cache, &mismatched));
    let mut alternate_quote = report.clone();
    alternate_quote.commission =
        Money::from_decimal(report.commission.as_decimal(), Currency::USDT()).unwrap();
    assert_eq!(
        position_settlement_applied(&cache, &alternate_quote),
        report.commission.is_zero(),
    );
    assert_eq!(events.len(), holdings.len());

    for &(owner, qty, cost, pnl, commission) in holdings {
        let (side, qty) = qty
            .strip_prefix('-')
            .map_or((PositionSide::Long, qty), |qty| (PositionSide::Short, qty));
        let position_id = PositionId::new(format!("{id}-{owner}"));
        let position = cache.position_ref(&position_id).unwrap();
        assert_eq!(position.side, PositionSide::Flat);
        assert_eq!(position.quantity, Quantity::from("0"));
        assert_eq!(position.realized_pnl, Some(Money::from(pnl)));
        assert_eq!(position.avg_px_open, Price::from(cost).as_decimal());
        assert_eq!(position.avg_px_close, Some(report.last_px.as_decimal()));
        assert_eq!(position.ts_closed, Some(report.ts_event));
        assert_eq!(position.replay_events.len(), 2);

        let Some(PositionReplayEvent::Settled {
            close,
            side: settled_side,
            qty: settled_qty,
            commission: fee,
            trade_id,
            ..
        }) = position.replay_events.last()
        else {
            panic!("Expected a native settlement for {position_id}");
        };

        assert_eq!(*settled_side, side);
        assert_eq!(*settled_qty, Quantity::from(qty));
        assert_eq!(*fee, Money::from(commission));
        assert_eq!(*trade_id, report.trade_id);
        assert_eq!(close.close_price, report.last_px);

        let closes: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                PositionEvent::PositionClosed(event) if event.position_id == position_id => {
                    Some(event)
                }
                _ => None,
            })
            .collect();

        let [closed] = closes.as_slice() else {
            panic!("Expected one close for {position_id}, was {closes:?}");
        };

        assert_eq!(closed.account_id, account_id);
        assert_eq!(closed.last_qty, Quantity::from(qty));
        assert_eq!(closed.last_px, report.last_px);
        assert_eq!(closed.realized_pnl, Some(Money::from(pnl)));
    }

    assert_eq!(
        cache.positions_open_count(None, Some(&id), None, Some(&account_id), None),
        0
    );
    let other = cache.position_ref(&other_position_id).unwrap();
    assert_eq!(other.account_id, other_account_id);
    assert_eq!(other.side, PositionSide::Long);
    assert_eq!(other.quantity, Quantity::from("11"));
    assert_eq!(other.avg_px_open, Price::from("0.25").as_decimal());
    assert_eq!(
        other.realized_pnl,
        Some(Money::zero(instrument.quote_currency()))
    );
    assert_eq!(other.replay_events.len(), 1);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_resolves_settled_outcome_rows() {
    // Outcome 20 has settled and is absent from `outcomeMeta`; its fill and
    // historical order resolve from the coin encoding, and settlement cancels
    // the resting order on the other side
    let mut settled_cancel = historical_order("#201", 240_002);
    settled_cancel["status"] = json!("outcomeSettledCanceled");
    let settlement = settlement_fill("#200", 240_003, "7", "1");
    let state = TestServerState::default();
    *state.user_fills_response.lock().await = Some(json!([user_fill("#200", 240_001), settlement]));
    *state.historical_orders_response.lock().await =
        Some(json!([historical_order("#200", 240_001), settled_cancel]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");

    let outcome_id = InstrumentId::from("20-YES-OUTCOME.HYPERLIQUID");
    let venue_order_id = VenueOrderId::from("240001");
    let fill_instrument_ids = mass
        .fill_reports()
        .get(&venue_order_id)
        .expect("settled outcome fill report")
        .iter()
        .map(|report| report.instrument_id)
        .collect::<Vec<_>>();
    let order_report = mass
        .order_reports()
        .get(&venue_order_id)
        .expect("settled outcome historical order report")
        .clone();
    assert_eq!(fill_instrument_ids, vec![outcome_id]);
    assert_eq!(order_report.instrument_id, outcome_id);
    assert_eq!(order_report.order_status, OrderStatus::Filled);
    assert!(
        mass.reports_complete(),
        "settled outcome rows must resolve and keep the snapshot complete",
    );

    let [settlement] = mass.position_settlements() else {
        panic!(
            "Expected one native settlement: {:?}",
            mass.position_settlements()
        );
    };

    assert_eq!(settlement.instrument_id, outcome_id);
    assert!(cache.borrow().instrument(&outcome_id).is_none());

    let mut command = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(outcome_id))
        .venue_order_id(Some(settlement.venue_order_id))
        .build()
        .unwrap();
    let settlement_fills = client.generate_fill_reports(command.clone()).await.unwrap();
    command.venue_order_id = Some(venue_order_id);
    let order_fills = client.generate_fill_reports(command).await.unwrap();
    assert!(settlement_fills.is_empty());
    assert_eq!(order_fills.len(), 1);
    assert_eq!(order_fills[0].venue_order_id, venue_order_id);
    assert!(!order_fills[0].is_settlement);

    client.disconnect().await.unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let mut manager =
        ExecutionManager::new(clock, cache, ExecutionManagerConfig::default()).unwrap();
    let result = manager.reconcile_execution_mass_status(&mass, &RefCell::new(engine));
    assert!(
        result.unresolved_positions.is_empty(),
        "{:?}",
        result.unresolved_positions
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_marks_unusable_spot_balance_incomplete() {
    let state = TestServerState::default();
    *state.spot_clearinghouse_response.lock().await = Some(json!({
        "balances": [
            { "coin": "NOCOIN", "token": 999, "total": "10", "hold": "0", "entryNtl": "0" },
        ],
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");

    assert!(mass.order_reports().is_empty());
    assert!(mass.fill_reports().is_empty());
    assert!(mass.position_reports().is_empty());
    assert!(
        !mass.reports_complete(),
        "an empty snapshot with an unresolvable spot balance is incomplete, not authoritatively clean",
    );
    assert_eq!(mass.lookback_start(), None);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_fails_closed_when_cloid_row_unusable(
    #[values(false, true)] worker: bool,
) {
    // The cloid probe matches a venue row whose instrument cannot be resolved;
    // with no venue_order_id or cached oid to fall back on, the lookup must
    // fail closed rather than convert the failure into "not found"
    let coid = ClientOrderId::new("O-20240101-000010");
    let cloid_hex = Cloid::from_client_order_id(coid).to_hex();

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([{
        "coin": "NOCOIN",
        "side": "B",
        "limitPx": "100.0",
        "sz": "1.0",
        "oid": 333_333,
        "timestamp": 1_700_000_000_000_u64,
        "origSz": "1.0",
        "cloid": cloid_hex,
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    let cmd = make_status_report_cmd(Some(coid), None);
    let err = generate_order_report(&client, &cmd, worker)
        .await
        .expect_err("a matched but unusable venue row must fail closed");

    assert!(
        format!("{err:#}").contains("Failed to resolve instrument"),
        "unexpected error: {err:#}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case("0xd8da6bf26964af9d7eed9e03e53415d37aa96045")]
#[case(" \t0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045 ")]
#[tokio::test(flavor = "multi_thread")]
async fn test_get_account_address_uses_explicit_account_address(#[case] explicit_address: &str) {
    let state = TestServerState::default();
    let last_user = state.last_clearinghouse_user.clone();
    let subscriptions = state.ws_subscriptions.clone();
    let addr = start_mock_server(state).await;

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("HYPERLIQUID-001");
    let client_id = *HYPERLIQUID_CLIENT_ID;
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *HYPERLIQUID_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = HyperliquidExecutionClientConfig {
        private_key: Some(TEST_PRIVATE_KEY.into()),
        base_url_http: Some(format!("http://{addr}/info")),
        base_url_exchange: Some(format!("http://{addr}/exchange")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        account_address: Some(explicit_address.to_string()),
        environment: HyperliquidEnvironment::Mainnet,
        ..HyperliquidExecutionClientConfig::default()
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = HyperliquidExecutionClient::new(core, config).unwrap();
    add_test_account_to_cache(&cache, account_id);

    client.connect().await.unwrap();
    assert!(client.is_connected());

    let captured = last_user
        .lock()
        .await
        .clone()
        .expect("clearinghouseState request must have been issued during connect");
    wait_until_async(
        || async { subscriptions.lock().await.len() == 4 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(captured, "0xd8da6bf26964af9d7eed9e03e53415d37aa96045",);
    assert_eq!(
        *subscriptions.lock().await,
        vec![
            json!({"type": "orderUpdates", "user": captured}),
            json!({"type": "userEvents", "user": captured}),
            json!({"type": "clearinghouseState", "user": captured}),
            json!({"type": "spotState", "user": captured, "isPortfolioMargin": false}),
        ],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_invalid_account_address_prevents_network_requests() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        *HYPERLIQUID_CLIENT_ID,
        *HYPERLIQUID_VENUE,
        OmsType::Netting,
        AccountId::from("HYPERLIQUID-001"),
        AccountType::Margin,
        None,
        Rc::new(RefCell::new(Cache::default())),
    );

    let config = HyperliquidExecutionClientConfig {
        private_key: Some(TEST_PRIVATE_KEY.into()),
        account_address: Some("0xinvalid".to_string()),
        base_url_http: Some(format!("http://{addr}/info")),
        base_url_exchange: Some(format!("http://{addr}/exchange")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        ..HyperliquidExecutionClientConfig::default()
    };

    let e = HyperliquidExecutionClient::new(core, config).unwrap_err();

    assert_eq!(
        e.to_string(),
        "bad request: Account address must be 20 bytes of valid hex"
    );
    assert_eq!(*state.info_requests.lock().await, Vec::<Value>::new());
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
    assert_eq!(*state.ws_subscriptions.lock().await, Vec::<Value>::new());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_stop_aborts_ws_stream_and_pending_tasks() {
    // stop() is the lifecycle counterpart to start(): it must abort the WS
    // stream handle, drain pending action tasks, mark the core disconnected and
    // stopped. Hold a submit task open with `pause_next_exchange` so the
    // pending-tasks assertion has something concrete to observe; an empty
    // tasks vec would satisfy `pending_tasks_all_finished()` vacuously.
    let state = TestServerState::default();
    state.pause_next_exchange.store(true, Ordering::Relaxed);
    let pause_release = state.pause_release.clone();
    let exchange_count = state.exchange_request_count.clone();
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();
    client.connect().await.unwrap();
    assert!(client.is_connected());

    let order = make_limit_order("O-STOP-PEND");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&order)).unwrap();

    // Wait until the mock has actually received the request, proving the
    // spawned task is parked at the post await before we call stop().
    wait_until_async(
        move || {
            let count = exchange_count.clone();
            async move { *count.lock().await >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(
        !client.pending_tasks_all_finished(),
        "submit_order task must be pending while the mock holds the response",
    );

    client.stop().unwrap();
    assert!(!client.is_connected());
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    // Idempotent: a second stop() is a no-op.
    client.stop().unwrap();

    // Release the held mock so its handler can return cleanly.
    pause_release.notify_one();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_stop_aborts_outcome_settlement_poll() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.outcome_settlement_poll_secs = 1;
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));

    client.start().unwrap();
    client.connect().await.unwrap();
    state.pause_next_info.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .expect("the settlement poll did not request outcome metadata");
    let requests_at_stop = state.info_requests.lock().await.clone();
    assert_eq!(requests_at_stop.last().unwrap()["type"], "outcomeMeta");

    client.stop().unwrap();
    tokio::time::timeout(
        Duration::from_secs(15),
        state.paused_info_finished.cancelled(),
    )
    .await
    .expect("stop did not abort the settlement poll's in-flight request");
    assert_eq!(*state.info_requests.lock().await, requests_at_stop);
    assert!(!client.is_connected());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn test_connect_times_out_when_account_never_registers() {
    let _capture_guard = capture_execution_warnings().await;
    let state = TestServerState::default();
    let addr = with_clock_hold(
        "Hyperliquid execution mock startup",
        start_mock_server(state),
    )
    .await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    let endpoint = Ustr::from("hyperliquid-user-streams");
    client.start().unwrap();

    // The socket stays registered until the live stream task joins, so observe the timeout warning
    // before resuming real time for teardown.
    let timeout_error = "Timeout waiting for account HYPERLIQUID-001 to be registered after 30s";
    let teardown_warning =
        format!("Connect failed after WS started, tearing down: {timeout_error}");
    let teardown_started = || EXECUTION_WARNINGS.0.lock().contains(&teardown_warning);

    let error = {
        let mut connect = std::pin::pin!(client.connect());

        let started = with_clock_hold("Hyperliquid execution account bootstrap", async {
            let event = tokio::select! {
                biased;
                result = &mut connect => panic!("connect finished before account registration: {result:?}"),
                event = rx.recv() => event.expect("account state sender closed"),
            };

            let ExecutionEvent::Account(account) = event else {
                panic!("expected initial account state, received {event:?}");
            };

            assert_eq!(account.account_id, AccountId::from("HYPERLIQUID-001"));
            assert!(cache.borrow().account(&account.account_id).is_none());
            assert!(poll!(&mut connect).is_pending());
            tokio::time::Instant::now()
        })
        .await;

        let teardown = poll_fn(|cx| {
            let result = connect.as_mut().poll(cx);
            if teardown_started() {
                Poll::Ready(result)
            } else {
                assert!(
                    result.is_pending(),
                    "connect returned without timing out: {result:?}"
                );
                Poll::Pending
            }
        });

        let deadline = Duration::from_secs(30);
        // Allow the polling interval and timer granularity after the deadline
        let bound = deadline + Duration::from_millis(20);
        let result = tokio::time::timeout_at(started + bound, teardown)
            .await
            .expect("account registration did not start teardown at the deadline");
        let elapsed = started.elapsed();
        assert!(
            (deadline..=bound).contains(&elapsed),
            "account registration started teardown outside the deadline window: {elapsed:?}"
        );

        // Teardown joins live runtime tasks, which keep real time
        tokio::time::resume();

        match result {
            Poll::Ready(result) => result.unwrap_err(),
            Poll::Pending => tokio::time::timeout(Duration::from_secs(15), connect)
                .await
                .expect("account registration timeout did not finish socket teardown")
                .unwrap_err(),
        }
    };

    assert_eq!(error.to_string(), timeout_error);
    assert!(!client.is_connected());
    assert!(client.pending_tasks_all_finished());
    assert!(registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[case("submit", false)]
#[case("submit", true)]
#[case("list", false)]
#[case("list", true)]
#[case("modify", false)]
#[case("modify", true)]
#[case("cancel", false)]
#[case("cancel", true)]
#[case("batch_cancel", false)]
#[case("batch_cancel", true)]
#[case("cancel_all", false)]
#[case("cancel_all", true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_command_venue_rejection_preserves_reason_once(
    #[case] command: &str,
    #[case] whole_request: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let fixture = load_json("exchange_error_messages.json");
    let errors = fixture["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 17);
    let cancel = matches!(command, "cancel" | "batch_cancel" | "cancel_all");
    let batch = matches!(command, "list" | "batch_cancel" | "cancel_all");
    let response_type = if cancel {
        "cancel"
    } else if command == "modify" {
        "modify"
    } else {
        "order"
    };

    for (index, error) in errors.iter().enumerate() {
        if cancel != (error["source"] == "Cancel") {
            continue;
        }
        let reason = error["message"].as_str().unwrap();
        let mut orders = Vec::new();

        for item in 0..if batch { 2 } else { 1 } {
            let id = format!("O-REJECTION-{index}-{item}");
            let order = if cancel {
                open_limit_order_in_cache(&cache, &id, &(81000 + item).to_string())
            } else {
                let order = make_limit_order(&id);
                cache
                    .borrow_mut()
                    .add_order(order.clone(), None, None, false)
                    .unwrap();
                order
            };
            orders.push(order);
        }
        *state.command_response_override.lock().await = Some(if whole_request {
            json!({"status": "err", "response": reason})
        } else {
            json!({"status": "ok", "response": {"type": response_type, "data": {
                "statuses": orders.iter().map(|_| json!({"error": reason})).collect::<Vec<_>>()
            }}})
        });

        let mut expected_causes = Vec::new();

        match command {
            "submit" => {
                let command = make_submit_cmd(&orders[0]);
                expected_causes.push(command.command_id);
                client.submit_order(command).unwrap();
            }
            "modify" => {
                let command = make_modify_cmd(&orders[0], Some(VenueOrderId::from("81234")));
                expected_causes.push(command.command_id);
                client.modify_order(command).unwrap();
            }
            "cancel" => {
                let command = make_cancel_entry(
                    orders[0].client_order_id(),
                    orders[0].venue_order_id().unwrap(),
                );
                expected_causes.push(command.command_id);
                client.cancel_order(command).unwrap();
            }
            "list" => {
                let order = &orders[0];
                let list = OrderList::new(
                    OrderListId::from("L-REJECTION"),
                    order.instrument_id(),
                    order.strategy_id(),
                    orders.iter().map(Order::client_order_id).collect(),
                    UnixNanos::default(),
                );

                let command_id = UUID4::new();
                expected_causes.extend(orders.iter().map(|_| command_id));
                client
                    .submit_order_list(SubmitOrderList::new(
                        order.trader_id(),
                        Some(*HYPERLIQUID_CLIENT_ID),
                        order.strategy_id(),
                        list,
                        orders.iter().map(|o| o.init_event().clone()).collect(),
                        None,
                        None,
                        None,
                        command_id,
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
            }
            "batch_cancel" => {
                let order = &orders[0];

                let cancels: Vec<_> = orders
                    .iter()
                    .map(|order| {
                        make_cancel_entry(order.client_order_id(), order.venue_order_id().unwrap())
                    })
                    .collect();

                expected_causes.extend(cancels.iter().map(|command| command.command_id));
                client
                    .batch_cancel_orders(BatchCancelOrders::new(
                        order.trader_id(),
                        Some(*HYPERLIQUID_CLIENT_ID),
                        order.strategy_id(),
                        order.instrument_id(),
                        cancels,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                    ))
                    .unwrap();
            }
            "cancel_all" => {
                let command = make_cancel_all_cmd(HYPERLIQUID_TEST_INSTRUMENT, OrderSide::Buy);
                expected_causes.extend(orders.iter().map(|_| command.command_id));
                client.cancel_all_orders(command).unwrap();
            }
            _ => unreachable!(),
        }
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;
        let mut outcomes = Vec::new();

        while let Ok(event) = rx.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                match event {
                    OrderEventAny::Submitted(_) => {}
                    OrderEventAny::Rejected(rejected) if matches!(command, "submit" | "list") => {
                        assert_eq!(rejected.reason.as_str(), reason);
                        assert!(!rejected.reconciliation);
                        assert_eq!(
                            rejected.causation_id,
                            expected_causes.get(outcomes.len()).copied()
                        );
                        outcomes.push(OrderEventAny::Rejected(rejected));
                    }
                    OrderEventAny::ModifyRejected(rejected) if command == "modify" => {
                        assert_eq!(rejected.reason.as_str(), reason);
                        assert!(!rejected.reconciliation);
                        assert_eq!(
                            rejected.causation_id,
                            expected_causes.get(outcomes.len()).copied()
                        );
                        outcomes.push(OrderEventAny::ModifyRejected(rejected));
                    }
                    OrderEventAny::CancelRejected(rejected) if cancel => {
                        assert_eq!(rejected.reason.as_str(), reason);
                        assert!(!rejected.reconciliation);
                        assert_eq!(
                            rejected.causation_id,
                            expected_causes.get(outcomes.len()).copied()
                        );
                        outcomes.push(OrderEventAny::CancelRejected(rejected));
                    }
                    other => panic!("Unexpected event: {other:?}"),
                }
            }
        }
        assert_eq!(outcomes.len(), orders.len(), "{command}: {reason}");
        for (event, order) in outcomes.iter().zip(&orders) {
            assert_eq!(event.trader_id(), order.trader_id());
            assert_eq!(event.strategy_id(), order.strategy_id());
            assert_eq!(event.instrument_id(), order.instrument_id());
            assert_eq!(event.client_order_id(), order.client_order_id());
            assert_eq!(event.account_id(), Some(AccountId::from("HYPERLIQUID-001")));
            assert_eq!(
                event.venue_order_id(),
                if command == "modify" {
                    Some(VenueOrderId::from("81234"))
                } else {
                    order.venue_order_id()
                }
            );
        }
    }
    client.disconnect().await.unwrap();
}

#[rstest]
#[case("modify")]
#[case("cancel")]
#[case("batch_cancel")]
#[case("cancel_all")]
#[tokio::test(flavor = "multi_thread")]
async fn test_command_after_stop_emits_denial(#[case] command: &str) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = open_limit_order_in_cache(&cache, "O-STOPPED-COMMAND", "87654");
    client.stop().unwrap();
    match command {
        "modify" => client
            .modify_order(make_modify_cmd(&order, order.venue_order_id()))
            .unwrap(),
        "cancel" => client
            .cancel_order(make_cancel_entry(
                order.client_order_id(),
                order.venue_order_id().unwrap(),
            ))
            .unwrap(),
        "batch_cancel" => client
            .batch_cancel_orders(BatchCancelOrders::new(
                order.trader_id(),
                Some(*HYPERLIQUID_CLIENT_ID),
                order.strategy_id(),
                order.instrument_id(),
                vec![make_cancel_entry(
                    order.client_order_id(),
                    order.venue_order_id().unwrap(),
                )],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        "cancel_all" => client
            .cancel_all_orders(make_cancel_all_cmd(
                HYPERLIQUID_TEST_INSTRUMENT,
                OrderSide::Buy,
            ))
            .unwrap(),
        _ => unreachable!(),
    }

    let events = if command == "modify" {
        drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await
    } else {
        drain_command_refusals(&client, &mut rx, OrderEventType::CancelDenied).await
    };
    assert_eq!(
        events,
        vec![(
            order.client_order_id(),
            "Hyperliquid execution client is shutting down".to_string()
        )]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        None
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_missing_asset_emits_denial() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let order = make_limit_order_on_instrument(
        "O-MODIFY-MISSING-ASSET",
        InstrumentId::from("NOPE-USD-PERP.HYPERLIQUID"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client
        .modify_order(make_modify_cmd(&order, Some(VenueOrderId::from("92345"))))
        .unwrap();
    let events = drain_command_refusals(&client, &mut rx, OrderEventType::ModifyDenied).await;
    assert_eq!(
        events,
        vec![(
            order.client_order_id(),
            "Asset index not found for symbol NOPE-USD-PERP".to_string()
        )]
    );
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert_eq!(
        client
            .ws_dispatch_state()
            .pending_modify(&order.client_order_id()),
        None
    );
    client.disconnect().await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum SingleOrderFills {
    Complete,
    AtVenueCap,
    Incomplete,
    InvalidCommission,
    RequestFails,
    Empty,
}

fn single_order_fills(kind: SingleOrderFills) -> Value {
    let mut fills = json!([
        capped_stop_fill("0.001", 1_754_000_001_000, 4),
        capped_stop_fill("0.0005", 1_754_000_001_000, 5),
    ]);

    match kind {
        SingleOrderFills::AtVenueCap => {
            let template = user_fill("ETH", 1);
            pad_to_venue_cap(&mut fills, &template, &["oid"]);
        }
        SingleOrderFills::Incomplete => {
            let mut unusable_fill = capped_stop_fill("0.0005", 1_754_000_001_000, 6);
            unusable_fill["coin"] = json!("NOCOIN");
            fills.as_array_mut().unwrap().push(unusable_fill);
            let mut foreign_fill = capped_stop_fill("0.0005", 1_754_000_001_000, 7);
            foreign_fill["cloid"] = json!("0x00000000000000000000000000000005");
            foreign_fill["fee"] = json!("invalid fee");
            fills.as_array_mut().unwrap().push(foreign_fill);
            let mut malformed_identity = capped_stop_fill("0.0005", 1_754_000_001_000, 8);
            malformed_identity["cloid"] = json!(7);
            fills.as_array_mut().unwrap().push(malformed_identity);
        }
        SingleOrderFills::InvalidCommission => fills[1]["fee"] = json!("100000000000000"),
        SingleOrderFills::Empty => fills = json!([]),
        SingleOrderFills::Complete | SingleOrderFills::RequestFails => {}
    }
    fills
}

async fn user_fills_reads(state: &TestServerState) -> usize {
    history_reads(&state.info_requests)
        .await
        .iter()
        .filter(|kind| *kind == "userFills")
        .count()
}

// Returns the lookup's report and how many userFills requests it made
async fn capped_stop_single_report(
    status_row: Value,
    fills: SingleOrderFills,
    worker: bool,
) -> (anyhow::Result<Option<OrderStatusReport>>, usize) {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    *state.order_status_response.lock().await =
        Some(json!({"status": "order", "order": status_row}));
    *state.user_fills_response.lock().await = Some(single_order_fills(fills));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    state.info_requests.lock().await.clear();
    if matches!(fills, SingleOrderFills::RequestFails) {
        state.fail_user_fills_count.store(1, Ordering::Relaxed);
    }

    let cmd = make_status_report_cmd(None, Some(VenueOrderId::from("200004")));
    let report = generate_order_report(&client, &cmd, worker).await;
    let reads = user_fills_reads(&state).await;

    client.disconnect().await.unwrap();
    (report, reads)
}

#[rstest]
#[case::complete_fills(true, "filled", "0.0", SingleOrderFills::Complete, ("0.0015", "0.0015"), 1)]
#[case::fills_at_venue_cap(true, "filled", "0.0", SingleOrderFills::AtVenueCap, ("0.002", "0.002"), 1)]
#[case::incomplete_fills(true, "filled", "0.0", SingleOrderFills::Incomplete, ("0.002", "0.002"), 1)]
#[case::fills_request_fails(true, "filled", "0.0", SingleOrderFills::RequestFails, ("0.002", "0.002"), 1)]
#[case::no_fills(true, "filled", "0.0", SingleOrderFills::Empty, ("0.002", "0.002"), 1)]
#[case::not_reduce_only(false, "filled", "0.0", SingleOrderFills::Complete, ("0.002", "0.002"), 0)]
#[case::untouched_canceled(true, "canceled", "0.002", SingleOrderFills::Complete, ("0.002", "0"), 0)]
#[case::ordinary_partial_cancel(false, "canceled", "0.0005", SingleOrderFills::Complete, ("0.002", "0.0015"), 0)]
#[case::canceled_with_fills(true, "canceled", "0.0005", SingleOrderFills::Complete, ("0.002", "0.0015"), 1)]
#[case::canceled_at_venue_cap(true, "canceled", "0.0005", SingleOrderFills::AtVenueCap, ("0.002", "0.0015"), 1)]
#[case::canceled_incomplete_history(true, "canceled", "0.0005", SingleOrderFills::Incomplete, ("0.002", "0.0015"), 1)]
#[case::canceled_without_fills(true, "canceled", "0.0005", SingleOrderFills::Empty, ("0.002", "0"), 1)]
#[case::canceled_fills_request_fails(true, "canceled", "0.0005", SingleOrderFills::RequestFails, ("0.002", "0"), 1)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_clamps_reduce_only_fill_to_fills(
    #[case] reduce_only: bool,
    #[case] status: &str,
    #[case] remaining: &str,
    #[case] fills: SingleOrderFills,
    #[case] expected_quantities: (&str, &str),
    #[case] expected_fills_reads: usize,
    #[values(false, true)] worker: bool,
) {
    let (expected_qty, expected_filled) = expected_quantities;
    let status_row = capped_stop_history(status, remaining, reduce_only)[0].clone();

    let (report, fills_reads) = capped_stop_single_report(status_row, fills, worker).await;
    let report = report.unwrap().expect("terminal stop report");

    assert_eq!(report.reduce_only, reduce_only);
    assert_eq!(report.quantity, Quantity::from(expected_qty));
    assert_eq!(report.filled_qty, Quantity::from(expected_filled));
    assert_eq!(fills_reads, expected_fills_reads);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_canceled_order_report_defers_invalid_commission(
    #[values(false, true)] worker: bool,
) {
    let status = capped_stop_history("canceled", "0.0005", true)[0].clone();

    let (report, reads) =
        capped_stop_single_report(status, SingleOrderFills::InvalidCommission, worker).await;

    let error = report.unwrap_err();
    assert!(format!("{error:#}").contains("Failed to create commission from fee"));
    assert_eq!(reads, 1);
}

#[rstest]
#[case::normal_client_id("O-TARGETED-REDUCE", true)]
#[case::hex_client_id("0x10000000000000000000000000000001", true)]
#[case::missed_acceptance("0x10000000000000000000000000000001", false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_companion_fills_keep_known_reduce_only_cloid(
    #[case] client_id: &str,
    #[case] accepted: bool,
    #[values(false, true)] worker: bool,
) {
    let client_order_id = ClientOrderId::new(client_id);
    let account_id = AccountId::from("HYPERLIQUID-001");
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let venue_order_id = VenueOrderId::from("200004");
    let cloid = Cloid::from_client_order_id(client_order_id).to_hex();
    let ts_init = UnixNanos::default();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .strategy_id(StrategyId::from("S-001"))
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.002"))
        .price(Price::from("49400.0"))
        .reduce_only(true)
        .build();
    order
        .apply(OrderEventAny::Submitted(OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            instrument_id,
            client_order_id,
            account_id,
            UUID4::new(),
            ts_init,
            ts_init,
            None,
        )))
        .unwrap();

    if accepted {
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                UUID4::new(),
                ts_init,
                ts_init,
                false,
                None,
            )))
            .unwrap();
    }

    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    let mut cancellation = capped_stop_history("canceled", "0.0", true)[0].clone();
    cancellation["order"]["origSz"] = json!("0.0");
    cancellation["order"]["cloid"] = json!(cloid);
    *state.order_status_response.lock().await =
        Some(json!({"status": "order", "order": cancellation}));
    let mut actual = capped_stop_fill("0.001", 1_754_000_001_000, 4);
    actual["cloid"] = json!(cloid);
    let mut wrong_cloid = capped_stop_fill("0.0005", 1_754_000_001_100, 5);
    wrong_cloid["cloid"] = json!("0x00000000000000000000000000000005");
    *state.user_fills_response.lock().await = Some(if accepted {
        json!([actual.clone(), wrong_cloid])
    } else {
        json!([actual.clone()])
    });

    let (mut client, mut events, cache, mut engine) =
        query_recovery_client(state.clone(), order).await;
    state.info_requests.lock().await.clear();

    let known_oid = accepted.then_some(venue_order_id);
    let probe = make_status_report_cmd(Some(client_order_id), known_oid);
    let status = generate_order_report(&client, &probe, worker)
        .await
        .unwrap()
        .unwrap();

    let companion = GenerateFillReports::new(
        UUID4::new(),
        ts_init,
        Some(instrument_id),
        Some(venue_order_id),
        None,
        None,
        None,
        Some(probe.command_id),
        None,
    );

    let fills = if worker {
        run_report_task(client.generate_fill_reports_task(&companion).unwrap())
            .await
            .unwrap()
    } else {
        client.generate_fill_reports(companion).await.unwrap()
    };

    assert_eq!(status.order_status, OrderStatus::Canceled);
    assert_eq!(status.client_order_id, Some(client_order_id));
    assert_eq!(status.quantity, Quantity::from("0.002"));
    assert_eq!(status.filled_qty, Quantity::from("0.001"));

    let [fill] = fills.as_slice() else {
        panic!("expected one owned trade, received {fills:?}")
    };

    let actual: HyperliquidFill = serde_json::from_value(actual).unwrap();
    assert_eq!(
        fill.trade_id,
        make_fill_trade_id(
            &actual.hash,
            actual.oid,
            actual.px,
            actual.sz,
            actual.time,
            actual.start_position
        )
    );
    assert_eq!(fill.account_id, account_id);
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.venue_order_id, venue_order_id);
    assert_eq!(fill.client_order_id, accepted.then_some(client_order_id));
    assert_eq!(fill.last_qty, Quantity::from("0.001"));
    assert_eq!(fill.last_px, Price::from("49900.0"));
    assert_eq!(fill.commission, Money::from("0.01 USDC"));
    assert!(events.try_recv().is_err());
    assert_eq!(user_fills_reads(&state).await, 2);

    client
        .query_order(make_query_order_cmd(client_order_id, known_oid))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    assert!(apply_query_events(&mut engine, &mut events).is_empty());

    let order = cache.borrow().order_owned(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.quantity(), Quantity::from("0.002"));
    assert_eq!(order.filled_qty(), Quantity::from("0.001"));
    assert_eq!(order.trade_ids(), vec![&fill.trade_id]);
    assert_eq!(
        order.commissions().get(&Currency::USDC()),
        Some(&fill.commission)
    );
    assert_eq!(user_fills_reads(&state).await, 3);
    let queries: Vec<_> = state
        .info_requests
        .lock()
        .await
        .iter()
        .filter(|row| row["type"] == "orderStatus")
        .map(|row| row["oid"].clone())
        .collect();

    let query_id = if accepted {
        json!(200_004)
    } else {
        json!(cloid)
    };

    assert_eq!(queries, vec![query_id; 2]);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::filled("filled", ("0.002", "0.0"), SingleOrderFills::Complete, "0.0015", "0.0015", 0)]
#[case::canceled_with_fills("canceled", ("0.002", "0.0005"), SingleOrderFills::Complete, "0.002", "0.0015", 2)]
#[case::canceled_without_fills("canceled", ("0.002", "0.0005"), SingleOrderFills::Empty, "0.002", "0", 0)]
#[case::unpriced_canceled_with_fills(
    "filled",
    ("0.002", "0.0005"),
    SingleOrderFills::Complete,
    "0.002",
    "0",
    2
)]
#[case::unknown_original_size("canceled", ("0.0", "0.0"), SingleOrderFills::Complete, "0", "0", 2)]
#[tokio::test(flavor = "multi_thread")]
async fn test_query_order_uses_reduce_only_fill_evidence(
    #[case] status: &str,
    #[case] sizes: (&str, &str),
    #[case] fills: SingleOrderFills,
    #[case] quantity: &str,
    #[case] filled_qty: &str,
    #[case] fill_count: usize,
) {
    let (original, remaining) = sizes;
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    let mut row = capped_stop_history(status, remaining, true)[0].clone();
    row["order"]["origSz"] = json!(original);
    *state.order_status_response.lock().await = Some(json!({
        "status": "order",
        "order": row,
    }));
    let raw_fills = single_order_fills(fills);
    *state.user_fills_response.lock().await = Some(raw_fills.clone());
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    client
        .query_order(make_query_order_cmd(
            ClientOrderId::new("O-QUERY-STOP"),
            Some(VenueOrderId::from("200004")),
        ))
        .unwrap();

    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let mut orders = Vec::new();
    let mut standalone_fills = Vec::new();

    for event in std::iter::from_fn(|| rx.try_recv().ok()) {
        match event {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => orders.push((report, vec![])),
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) => {
                orders.push((report, fills));
            }
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => standalone_fills.push(*fill),
            _ => {}
        }
    }

    let [(report, bundled_fills)] = orders.as_slice() else {
        panic!("expected one order report, received {orders:?}");
    };

    let expected_status = if status == "filled" && remaining == "0.0" {
        OrderStatus::Filled
    } else {
        OrderStatus::Canceled
    };

    assert_eq!(report.venue_order_id, VenueOrderId::from("200004"));
    assert_eq!(report.order_status, expected_status);
    assert_eq!(report.quantity, Quantity::from(quantity));
    assert_eq!(report.filled_qty, Quantity::from(filled_qty));

    let fills = if expected_status == OrderStatus::Canceled
        && (report.quantity.is_zero() || report.price.is_none())
    {
        assert!(bundled_fills.is_empty());
        assert!(
            standalone_fills
                .iter()
                .all(|fill| fill.client_order_id.is_none())
        );
        assert_external_cancel_with_fills(&cache, report, &standalone_fills);
        &standalone_fills
    } else {
        assert!(standalone_fills.is_empty());
        bundled_fills
    };

    assert_eq!(fills.len(), fill_count);

    for (fill, raw) in fills.iter().zip(raw_fills.as_array().unwrap()) {
        let raw: HyperliquidFill = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(fill.venue_order_id, report.venue_order_id);
        assert_eq!(fill.instrument_id, report.instrument_id);
        assert_eq!(fill.account_id, report.account_id);
        assert_eq!(fill.order_side, OrderSide::Sell);
        assert_eq!(
            fill.trade_id,
            make_fill_trade_id(
                &raw.hash,
                raw.oid,
                raw.px,
                raw.sz,
                raw.time,
                raw.start_position
            )
        );
        assert_eq!(fill.last_qty.as_decimal(), raw.sz);
        assert_eq!(fill.last_px, Price::from("49900.0"));
        assert_eq!(fill.commission, Money::from("0.01 USDC"));
    }

    client.disconnect().await.unwrap();
}

fn assert_external_cancel_with_fills(
    cache: &Rc<RefCell<Cache>>,
    report: &OrderStatusReport,
    fills: &[FillReport],
) {
    add_test_perp_instrument_to_cache(cache);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.reconcile_order_status_report(report);
    for fill in fills {
        engine.reconcile_fill_report(fill);
    }

    let cache = cache.borrow();
    let order = cache
        .client_order_id(&report.venue_order_id)
        .and_then(|id| cache.order(id))
        .unwrap();

    if report.quantity.is_zero() {
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("0.0015"));
    } else {
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from("0.002"));
    }

    assert_eq!(order.filled_qty(), Quantity::from("0.0015"));
    assert_eq!(
        order.commissions().get(&Currency::USDC()),
        Some(&Money::from("0.02 USDC"))
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::await_holding_refcell_ref,
    reason = "worker report collections must finish without accessing the borrowed live cache"
)]
async fn test_report_tasks_match_inline_fields() {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([
        frontend_order("BTC", 101),
        frontend_order("ETH", 102),
    ]));
    *state.user_fills_response.lock().await =
        Some(json!([user_fill("BTC", 101), user_fill("ETH", 102),]));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    let instrument = Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT));

    let orders = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        instrument,
        None,
        None,
        None,
        None,
        None,
    );

    let fills = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument,
        None,
        Some(UnixNanos::from(1_700_000_000_000_000_000_u64)),
        Some(UnixNanos::from(1_700_000_000_000_000_000_u64)),
        None,
        None,
        None,
    );

    let positions = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument,
        None,
        None,
        None,
        None,
        None,
    );
    let single = make_status_report_cmd(None, Some(VenueOrderId::from("101")));
    let inline_single = client
        .generate_order_status_report(&single)
        .await
        .unwrap()
        .unwrap();
    let inline_orders = client.generate_order_status_reports(&orders).await.unwrap();
    let inline_fills = client.generate_fill_reports(fills.clone()).await.unwrap();
    let inline_positions = client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();

    let single_task = client.generate_order_status_report_task(&single).unwrap();
    let orders_task = client.generate_order_status_reports_task(&orders).unwrap();
    let fills_task = client.generate_fill_reports_task(&fills).unwrap();
    let positions_task = client
        .generate_position_status_reports_task(&positions)
        .unwrap();
    let cache_borrow = cache.borrow_mut();
    let core_thread = std::thread::current().id();

    for collection in [
        single_task.collection,
        orders_task.collection,
        fills_task.collection,
        positions_task.collection,
    ] {
        tokio::spawn(async move {
            assert_ne!(std::thread::current().id(), core_thread);
            collection.await;
        })
        .await
        .unwrap();
    }

    drop(cache_borrow);
    let worker_single = (single_task.finish)().unwrap().unwrap();
    let worker_orders = (orders_task.finish)().unwrap();
    let worker_fills = (fills_task.finish)().unwrap();
    let worker_positions = (positions_task.finish)().unwrap();

    assert_eq!(inline_orders.len(), 1);
    assert_eq!(inline_fills.len(), 1);
    assert_eq!(inline_positions.len(), 1);
    assert_report_fields(&inline_single, &worker_single, false);
    assert_report_fields(&inline_orders[0], &worker_orders[0], false);
    assert_report_fields(&inline_fills[0], &worker_fills[0], false);
    assert_report_fields(&inline_positions[0], &worker_positions[0], true);
    client.disconnect().await.unwrap();
}

fn assert_report_fields<T: serde::Serialize>(inline: &T, worker: &T, position: bool) {
    let mut inline = serde_json::to_value(inline).unwrap();
    let mut worker = serde_json::to_value(worker).unwrap();
    assert_ne!(inline["report_id"], worker["report_id"]);
    assert_ne!(worker["ts_init"], json!(0));

    if position {
        assert_eq!(inline["ts_last"], inline["ts_init"]);
        assert_eq!(worker["ts_last"], worker["ts_init"]);
        inline.as_object_mut().unwrap().remove("ts_last");
        worker.as_object_mut().unwrap().remove("ts_last");
    }

    for value in [&mut inline, &mut worker] {
        value.as_object_mut().unwrap().remove("report_id");
        value.as_object_mut().unwrap().remove("ts_init");
    }

    assert_eq!(worker, inline);
}

#[rstest]
#[case::pending("pending", true)]
#[case::promoted("promoted", false)]
#[case::released("released", false)]
#[case::late_fill("fill", false)]
#[case::newer_cancel("newer", false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_order_report_task_finishes_with_current_modify_state(
    #[case] transition: &str,
    #[case] suppressed: bool,
) {
    let state = TestServerState::default();

    let status = if transition == "fill" {
        "filled"
    } else {
        "canceled"
    };

    let report_oid = if transition == "newer" { 102 } else { 101 };
    let mut row = historical_order("BTC", report_oid);
    row["status"] = json!(status);

    if transition == "newer" || transition == "promoted" {
        row["order"]["sz"] = json!("0.04");
    }

    *state.order_status_response.lock().await = Some(json!({"status": "order", "order": row}));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    let coid = ClientOrderId::from("O-REPORT-CURRENT");
    let old_oid = VenueOrderId::from("101");
    let dispatch = client.ws_dispatch_state();
    dispatch.record_venue_order_id(coid, old_oid);
    let report_oid = VenueOrderId::from(report_oid.to_string());
    let command = make_status_report_cmd(Some(coid), Some(report_oid));
    let task = client.generate_order_status_report_task(&command).unwrap();
    tokio::spawn(task.collection).await.unwrap();

    dispatch.mark_pending_modify(coid, old_oid, Quantity::from("0.2"), None);

    if transition != "pending" && transition != "newer" {
        dispatch.clear_pending_modify(&coid);
    }

    if transition == "promoted" || transition == "fill" {
        dispatch.record_venue_order_id(coid, VenueOrderId::from("102"));
    }

    let result = (task.finish)();

    if suppressed {
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("order status report for superseded leg on {coid}"),
        );
    } else {
        let report = result.unwrap().unwrap();
        assert_eq!(report.venue_order_id, report_oid);
        assert_eq!(report.quantity, Quantity::from("0.1"));
        assert_eq!(
            report.filled_qty,
            Quantity::from(if transition == "newer" || transition == "promoted" {
                "0.06"
            } else {
                "0.1"
            }),
        );
        assert_eq!(
            report.order_status,
            if transition == "fill" {
                OrderStatus::Filled
            } else {
                OrderStatus::Canceled
            }
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cloid_promotion(false, true)]
#[case::cloid_superseded(true, true)]
#[case::oid_active(false, false)]
#[case::oid_superseded(true, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_order_report_task_finishes_accepted_with_current_binding(
    #[case] superseded: bool,
    #[case] cloid_lookup: bool,
) {
    let state = TestServerState::default();
    let order = make_limit_order("O-REPORT-PROMOTE");
    let coid = order.client_order_id();
    let mut row = frontend_order("BTC", 102);

    if cloid_lookup {
        row["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
    }

    *state.frontend_open_orders_response.lock().await = Some(json!([row]));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let dispatch = client.ws_dispatch_state();
    dispatch.register_context(OrderContext::from(&order));
    dispatch.record_venue_order_id(coid, VenueOrderId::from("101"));
    let cmd = make_status_report_cmd(
        Some(coid),
        (!cloid_lookup).then(|| VenueOrderId::from("102")),
    );
    let task = client.generate_order_status_report_task(&cmd).unwrap();
    tokio::spawn(task.collection).await.unwrap();
    assert!(rx.try_recv().is_err());
    let current_oid = VenueOrderId::from(if superseded { "103" } else { "101" });
    dispatch.record_venue_order_id(coid, current_oid);
    dispatch.mark_pending_modify(coid, current_oid, Quantity::from("0.2"), None);
    let result = (task.finish)();

    if superseded {
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("order status report for superseded leg on {coid}"),
        );
    } else {
        assert_eq!(
            result.unwrap().unwrap().venue_order_id,
            VenueOrderId::from("102")
        );
    }

    assert_eq!(
        dispatch.cached_venue_order_id(&coid),
        Some(if cloid_lookup && !superseded {
            VenueOrderId::from("102")
        } else {
            current_oid
        })
    );
    assert_eq!(
        dispatch.has_pending_modify(&coid),
        superseded || !cloid_lookup
    );

    if superseded || !cloid_lookup {
        assert!(rx.try_recv().is_err());
    } else {
        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Updated(event)) = event else {
            panic!("expected replacement update");
        };

        assert_eq!(event.venue_order_id, Some(VenueOrderId::from("102")));
        assert_eq!(event.quantity, Quantity::from("0.2"));
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_order_report_task_defers_cached_older_triggered_leg() {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    let mut row = historical_order("BTC", 101);
    row["status"] = json!("triggered");
    *state.order_status_response.lock().await = Some(json!({"status": "order", "order": row}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let order = open_limit_order_in_cache(&cache, "O-REPORT-CACHED-TRIGGERED", "101");
    let coid = order.client_order_id();
    let dispatch = client.ws_dispatch_state();
    dispatch.record_venue_order_id(coid, VenueOrderId::from("101"));
    let cmd = make_status_report_cmd(Some(coid), None);
    let task = client.generate_order_status_report_task(&cmd).unwrap();
    state.pause_next_info.store(true, Ordering::Release);

    let worker = tokio::spawn(task.collection);
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    let newer_oid = VenueOrderId::from("102");
    cache
        .borrow_mut()
        .add_venue_order_id(&coid, &newer_oid, true)
        .unwrap();
    dispatch.record_venue_order_id(coid, newer_oid);
    state.info_release.notify_one();
    worker.await.unwrap();
    let result = (task.finish)();
    let requests = state.info_requests.lock().await;
    let oid_queries: Vec<_> = requests
        .iter()
        .filter(|request| request["type"] == "orderStatus")
        .map(|request| request["oid"].clone())
        .collect();
    assert_eq!(oid_queries, vec![json!(101)]);
    assert_eq!(
        result.unwrap_err().to_string(),
        format!("order status report for superseded leg on {coid}"),
    );
    assert_eq!(dispatch.cached_venue_order_id(&coid), Some(newer_oid));
    assert!(rx.try_recv().is_err());
    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_uses_instruments_before_connect(#[values(false, true)] worker: bool) {
    let state = TestServerState::default();
    *state.user_fills_response.lock().await = Some(json!([user_fill("BTC", 101)]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_perp_instrument_to_cache(&cache);
    let instrument = cache
        .borrow()
        .instrument(&InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .unwrap()
        .clone();
    client.on_instrument(instrument);

    let command = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = generate_fills(&client, command, worker).await.unwrap();

    assert!(!client.is_connected());
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)
    );
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("101"));
    assert_eq!(reports[0].last_px, Price::from("100.00"));
    assert_eq!(reports[0].last_px.precision, 2);
    assert_eq!(reports[0].last_qty, Quantity::from("0.10000"));
    assert_eq!(reports[0].last_qty.precision, 5);
    assert_eq!(state.ws_connections.load(Ordering::Relaxed), 0);
    let requests = state.info_requests.lock().await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["type"] == "allPerpMetas")
            .count(),
        0
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_task_observes_instrument_update_during_collection() {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order("BTC", 101)]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    let cmd = make_status_report_cmd(None, Some(VenueOrderId::from("101")));
    let task = client.generate_order_status_report_task(&cmd).unwrap();
    state.pause_next_info.store(true, Ordering::Release);

    let worker = tokio::spawn(task.collection);
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    add_test_perp_instrument_to_cache(&cache);

    let InstrumentAny::CryptoPerpetual(mut instrument) = cache
        .borrow()
        .instrument(&InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
        .unwrap()
        .clone()
    else {
        unreachable!();
    };

    let ts = get_atomic_clock_realtime().get_time_ns();
    instrument.ts_event = ts;
    instrument.ts_init = ts;
    client.on_instrument(InstrumentAny::CryptoPerpetual(instrument));
    state.info_release.notify_one();
    worker.await.unwrap();
    let report = (task.finish)().unwrap().unwrap();
    assert_eq!(report.quantity.precision, 5);
    assert_eq!(report.price.unwrap().precision, 2);
    assert_eq!(report.venue_order_id, VenueOrderId::from("101"));
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::mainnet(HyperliquidEnvironment::Mainnet)]
#[case::testnet(HyperliquidEnvironment::Testnet)]
#[ignore = "requires explicit live validation approval and Hyperliquid credentials"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_live_execution_report_tasks(#[case] environment: HyperliquidEnvironment) {
    let http = HyperliquidHttpClient::from_env(environment).unwrap();
    let instrument_client = http.clone();
    let instruments = tokio::spawn(async move { instrument_client.request_instruments().await })
        .await
        .unwrap()
        .unwrap();
    assert!(!instruments.is_empty());

    let (mut client, _rx, _cache) =
        create_test_execution_client_from_config(HyperliquidExecutionClientConfig {
            environment,
            ..HyperliquidExecutionClientConfig::default()
        });

    for instrument in instruments {
        client.on_instrument(instrument);
    }

    let instrument = Some(InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT));

    let orders = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        instrument,
        None,
        None,
        None,
        None,
        None,
    );

    let fills = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let positions = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument,
        None,
        None,
        None,
        None,
        None,
    );
    let order_reports =
        run_report_task(client.generate_order_status_reports_task(&orders).unwrap())
            .await
            .unwrap();
    let fill_reports = run_report_task(client.generate_fill_reports_task(&fills).unwrap())
        .await
        .unwrap();
    let position_reports = run_report_task(
        client
            .generate_position_status_reports_task(&positions)
            .unwrap(),
    )
    .await
    .unwrap();
    let oid = order_reports
        .first()
        .map(|report| report.venue_order_id)
        .or_else(|| fill_reports.first().map(|report| report.venue_order_id));

    let oid = if let Some(oid) = oid {
        oid
    } else {
        let user = http.get_account_address().unwrap();
        let history = http.info_historical_orders(&user).await.unwrap();
        history.first().map_or(VenueOrderId::from("0"), |entry| {
            VenueOrderId::from(entry.order.oid.to_string())
        })
    };

    let single = make_status_report_cmd(None, Some(oid));
    let report = run_report_task(client.generate_order_status_report_task(&single).unwrap())
        .await
        .unwrap();

    if let Some(report) = report {
        assert_eq!(report.venue_order_id, oid);
    }

    assert!(
        order_reports
            .iter()
            .all(|report| report.account_id == client.account_id())
    );
    assert!(
        fill_reports
            .iter()
            .all(|report| report.account_id == client.account_id())
    );
    assert!(
        position_reports
            .iter()
            .all(|report| report.account_id == client.account_id())
    );
    println!("{environment:?}: all four execution report task paths complete on workers");
}

#[rstest]
#[case::orders("orders", "failed to generate order status reports")]
#[case::fills("fills", "failed to generate fill reports")]
#[case::positions("positions", "failed to generate position status reports")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_report_tasks_preserve_collection_errors(#[case] kind: &str, #[case] context: &str) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    *state.frontend_open_orders_response.lock().await =
        Some(json!([frontend_order("UNKNOWN", 101)]));
    *state.user_fills_response.lock().await = Some(json!([user_fill("UNKNOWN", 101)]));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("UNKNOWN"));

    let (inline, worker) = match kind {
        "orders" => {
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
            (
                client
                    .generate_order_status_reports(&cmd)
                    .await
                    .unwrap_err(),
                run_report_task(client.generate_order_status_reports_task(&cmd).unwrap())
                    .await
                    .unwrap_err(),
            )
        }
        "fills" => {
            let cmd = GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            (
                client.generate_fill_reports(cmd.clone()).await.unwrap_err(),
                run_report_task(client.generate_fill_reports_task(&cmd).unwrap())
                    .await
                    .unwrap_err(),
            )
        }
        "positions" => {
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
            (
                client
                    .generate_position_status_reports(&cmd)
                    .await
                    .unwrap_err(),
                run_report_task(client.generate_position_status_reports_task(&cmd).unwrap())
                    .await
                    .unwrap_err(),
            )
        }
        _ => unreachable!(),
    };

    assert_eq!(inline.to_string(), context);
    assert_eq!(format!("{worker:#}"), format!("{inline:#}"));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_canceled_report_task_never_promotes_replacement() {
    let state = TestServerState::default();
    let order = make_limit_order("O-REPORT-CANCELED");
    let coid = order.client_order_id();
    let mut row = frontend_order("BTC", 102);
    row["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
    *state.frontend_open_orders_response.lock().await = Some(json!([row]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let dispatch = client.ws_dispatch_state();
    dispatch.register_context(OrderContext::from(&order));
    dispatch.record_venue_order_id(coid, VenueOrderId::from("101"));
    dispatch.mark_pending_modify(coid, VenueOrderId::from("101"), Quantity::from("0.2"), None);
    let cmd = make_status_report_cmd(Some(coid), None);
    let task = client.generate_order_status_report_task(&cmd).unwrap();
    state.pause_next_info.store(true, Ordering::Release);

    let worker = tokio::spawn(task.collection);
    tokio::time::timeout(Duration::from_secs(5), state.info_started.notified())
        .await
        .unwrap();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(
        (task.finish)().unwrap_err().to_string(),
        "report collection stopped without a result"
    );
    assert_eq!(
        dispatch.cached_venue_order_id(&coid),
        Some(VenueOrderId::from("101"))
    );
    assert!(dispatch.has_pending_modify(&coid));
    assert!(rx.try_recv().is_err());
    state.info_release.notify_one();
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::all(None, 3)]
#[case::perp(Some(vec![HyperliquidProductType::Perp]), 1)]
#[case::spot(Some(vec![HyperliquidProductType::Spot]), 1)]
#[case::outcome(Some(vec![HyperliquidProductType::Outcome]), 1)]
#[case::spot_perp(Some(vec![HyperliquidProductType::Spot, HyperliquidProductType::Perp]), 2)]
#[case::spot_outcome(Some(vec![HyperliquidProductType::Spot, HyperliquidProductType::Outcome]), 2)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_mass_status(
    #[case] products: Option<Vec<HyperliquidProductType>>,
    #[case] count: usize,
) {
    let state = TestServerState::default();
    let coins = ["BTC", "vntls:TOKEN", "#200"];
    *state.frontend_open_orders_response.lock().await = Some(Value::Array(
        coins
            .iter()
            .enumerate()
            .map(|(i, coin)| frontend_order(coin, 100 + i as u64))
            .collect(),
    ));
    *state.user_fills_response.lock().await = Some(Value::Array(
        coins
            .iter()
            .enumerate()
            .map(|(i, coin)| user_fill(coin, 200 + i as u64))
            .collect(),
    ));
    *state.historical_orders_response.lock().await = Some(Value::Array(
        coins
            .iter()
            .enumerate()
            .map(|(i, coin)| historical_order(coin, 200 + i as u64))
            .collect(),
    ));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));
    *state.spot_clearinghouse_response.lock().await = Some(json!({"balances": [
        {"coin": "vntls:TOKEN", "token": 1, "total": "2", "hold": "0", "entryNtl": "1"},
        {"coin": "+200", "token": 100_000_200, "total": "2", "hold": "0", "entryNtl": "1"},
    ]}));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    if let Some(products) = &products {
        config.product_types.clone_from(products);
    }
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    let instrument_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());

    let mass = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(mass.reports_complete());
    assert_eq!(mass.order_reports().len(), 2 * count);
    assert_eq!(mass.fill_reports().len(), count);
    assert_eq!(mass.position_reports().len(), count);
    for report in mass.order_reports().values() {
        assert!(client.provides_bulk_position_coverage(report.instrument_id));

        if let Some(products) = &products {
            assert!(products.contains(
                &HyperliquidProductType::from_symbol(report.instrument_id.symbol.as_str()).unwrap()
            ));
        }
    }

    for id in [
        "BTC-USD-PERP.HYPERLIQUID",
        "vntls:TOKEN-USDC-SPOT.HYPERLIQUID",
        "20-YES-OUTCOME.HYPERLIQUID",
    ] {
        let id = InstrumentId::from(id);
        let expected = products.as_ref().is_none_or(|products| {
            products.contains(&HyperliquidProductType::from_symbol(id.symbol.as_str()).unwrap())
        });
        assert_eq!(client.provides_bulk_position_coverage(id), expected);
    }
    assert!(!client.provides_bulk_position_coverage(InstrumentId::from("BTC-USD-PERP.OTHER")));
    let requests = state.info_requests.lock().await;

    if products
        .as_ref()
        .is_some_and(|products| !products.contains(&HyperliquidProductType::Perp))
    {
        assert!(
            requests
                .iter()
                .all(|request| request["type"] != "clearinghouseState")
        );
    }

    if products.as_ref().is_some_and(|products| {
        products
            .iter()
            .all(|product| *product == HyperliquidProductType::Perp)
    }) {
        assert!(
            requests
                .iter()
                .all(|request| request["type"] != "spotClearinghouseState")
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_denies_before_submission() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Spot];
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();
    let order = make_limit_order("O-PRODUCT-SCOPE");
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client.submit_order(make_submit_cmd(&order)).unwrap();

    let event = rx.try_recv().expect("scope rejection must be synchronous");
    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("expected OrderDenied, received {event:?}");
    };
    assert_eq!(denied.client_order_id, order.client_order_id());
    assert!(denied.reason.contains("outside execution product scope"));
    assert!(rx.try_recv().is_err());
    assert_eq!(*state.exchange_request_count.lock().await, 0);
    assert!(state.info_requests.lock().await.is_empty());
}

#[rstest]
#[case::excluded(false)]
#[case::included(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_preserves_snapshot_completeness(#[case] included: bool) {
    let state = TestServerState::default();
    *state.user_fills_response.lock().await = Some(json!([
        user_fill("BTC", 101),
        user_fill("NOCOIN", 102),
        user_fill("#200", 103),
    ]));
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![if included {
        HyperliquidProductType::Perp
    } else {
        HyperliquidProductType::Outcome
    }];
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    let id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    client.on_instrument(cache.borrow().instrument(&id).unwrap().clone());

    let mass = client.generate_mass_status(None).await.unwrap().unwrap();

    assert_eq!(mass.reports_complete(), !included);
    assert_eq!(mass.fill_reports().len(), 1);
    let expected_oid = VenueOrderId::from(if included { "101" } else { "103" });
    assert!(mass.fill_reports().contains_key(&expected_oid));
}

#[rstest]
#[case::excluded(HyperliquidProductType::Spot, true)]
#[case::covered(HyperliquidProductType::Perp, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_does_not_flatten_excluded_position(
    #[case] product: HyperliquidProductType,
    #[case] remains_open: bool,
) {
    let state = TestServerState::default();
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));
    let addr = start_mock_server(state.clone()).await;
    let (mut original, _rx, original_cache) = create_test_execution_client(addr);
    add_test_perp_instrument_to_cache(&original_cache);
    let id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let instrument = original_cache.borrow().instrument(&id).unwrap().clone();
    original.on_instrument(instrument.clone());
    let initial_mass = original.generate_mass_status(None).await.unwrap().unwrap();
    assert_eq!(initial_mass.position_reports().len(), 1);

    let mut flat = clearinghouse_position("BTC");
    flat["assetPositions"][0]["position"]["szi"] = json!("0");
    *state.perp_clearinghouse_response.lock().await = Some(flat);
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product];
    let cache = original_cache;
    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        *HYPERLIQUID_CLIENT_ID,
        *HYPERLIQUID_VENUE,
        OmsType::Netting,
        AccountId::from("HYPERLIQUID-001"),
        AccountType::Margin,
        None,
        cache.clone(),
    );
    let mut client = HyperliquidExecutionClient::new(core, config).unwrap();
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.on_instrument(instrument);
    let scoped_mass = client.generate_mass_status(None).await.unwrap().unwrap();
    assert!(scoped_mass.reports_complete());
    assert_eq!(
        scoped_mass.position_reports().len(),
        usize::from(!remains_open)
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    manager.reconcile_execution_mass_status(&initial_mass, &engine);
    assert_eq!(
        cache
            .borrow()
            .positions_open(None, Some(&id), None, None, None)
            .len(),
        1
    );

    let check =
        manager.prepare_position_report_check(UUID4::new(), &engine.borrow().get_all_clients());
    let key = (id, AccountId::from("HYPERLIQUID-001"));
    assert!(match &check.client_coverage[&key] {
        ReportClientCoverage::Unavailable(_) => remains_open,
        ReportClientCoverage::Resolved(_) => !remains_open,
        ReportClientCoverage::Unresolved => false,
    });

    manager.reconcile_execution_mass_status(&scoped_mass, &engine);

    assert_eq!(
        cache
            .borrow()
            .positions_open(None, Some(&id), None, None, None)
            .len(),
        usize::from(remains_open)
    );

    if remains_open {
        let cache = cache.borrow();
        let positions = cache.positions_open(None, Some(&id), None, None, None);
        assert_eq!(positions[0].quantity, Quantity::from("0.10000"));
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_preserves_cached_perp_order_across_checks() {
    let order = query_recovery_order();
    let client_order_id = order.client_order_id();
    let instrument_id = order.instrument_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order(
        "BTC",
        venue_order_id.as_str().parse().unwrap()
    )]));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Spot];
    let (client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    add_test_account_to_cache(&cache, order.account_id().unwrap());
    cache
        .borrow_mut()
        .add_order(order, None, Some(*HYPERLIQUID_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().build_index();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let mut manager = ExecutionManager::new(
        clock,
        cache.clone(),
        ExecutionManagerConfig {
            open_check_open_only: false,
            open_check_lookback_mins: None,
            open_check_missing_retries: 1,
            max_single_order_queries_per_cycle: 1,
            single_order_query_delay_ms: 0,
            ..Default::default()
        },
    )
    .unwrap();

    for cycle in 1..=3 {
        let events = manager.check_open_orders(&engine.get_all_clients()).await;
        for event in &events {
            engine.process(event);
        }

        assert!(
            events.is_empty(),
            "targeted check emitted events in cycle {cycle}"
        );
        assert_eq!(manager.recon_check_retry_count(&client_order_id), 0);

        let queries = manager.check_open_order_queries();
        let [TradingCommand::QueryOrder(query)] = queries.as_slice() else {
            panic!("Expected one fallback order query in cycle {cycle}");
        };
        assert_eq!(query.client_order_id, client_order_id);
        assert_eq!(query.instrument_id, instrument_id);
        assert_eq!(query.venue_order_id, Some(venue_order_id));
        let e = engine.get_all_clients()[0]
            .query_order(query.clone())
            .unwrap_err();
        assert!(e.to_string().contains("outside execution product scope"));
        assert!(rx.try_recv().is_err());

        let cache = cache.borrow();
        let cached = cache.order(&client_order_id).unwrap();
        assert_eq!(cached.status(), OrderStatus::Accepted, "cycle {cycle}");
        assert_eq!(cached.venue_order_id(), Some(venue_order_id));
        assert_eq!(
            cache.client_id(&client_order_id),
            Some(&*HYPERLIQUID_CLIENT_ID)
        );
    }

    let requests = state.info_requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|request| request["type"] == "frontendOpenOrders")
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_rejects_order_query() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Spot];
    let (client, _rx, _cache) = create_test_execution_client_from_config(config);

    let e = client
        .query_order(make_query_order_cmd(
            ClientOrderId::from("O-PERP"),
            Some(VenueOrderId::from("101")),
        ))
        .unwrap_err();

    assert!(e.to_string().contains("outside execution product scope"));
    assert!(state.info_requests.lock().await.is_empty());
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_rejects_single_order_report(
    #[values(false, true)] worker: bool,
    #[values(false, true)] instrument_filter: bool,
) {
    let state = TestServerState::default();
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order("BTC", 101)]));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Spot];
    let (client, _rx, _cache) = create_test_execution_client_from_config(config);
    let mut command = make_status_report_cmd(None, Some(VenueOrderId::from("101")));
    if !instrument_filter {
        command.instrument_id = None;
    }

    let e = generate_order_report(&client, &command, worker)
        .await
        .unwrap_err();

    assert!(format!("{e:#}").contains("outside execution product scope"));
    if instrument_filter {
        assert!(state.info_requests.lock().await.is_empty());
    }
}

#[rstest]
#[case::submit("submit", OrderEventType::Denied)]
#[case::list("list", OrderEventType::Denied)]
#[case::modify("modify", OrderEventType::ModifyDenied)]
#[case::cancel("cancel", OrderEventType::CancelDenied)]
#[case::cancel_all("cancel_all", OrderEventType::CancelDenied)]
#[case::batch_cancel("batch_cancel", OrderEventType::CancelDenied)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_denies_order_commands(
    #[case] operation: &str,
    #[case] expected_event: OrderEventType,
    #[values(HyperliquidProductType::Spot, HyperliquidProductType::Perp)]
    product: HyperliquidProductType,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product];
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let order = if matches!(operation, "submit" | "list") {
        let order = make_limit_order("O-SCOPE-SUBMIT");
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        order
    } else {
        open_limit_order_in_cache(&cache, "O-SCOPE-MANAGED", "900029")
    };
    let cancel = make_cancel_entry(order.client_order_id(), VenueOrderId::from("900029"));

    match operation {
        "submit" => client.submit_order(make_submit_cmd(&order)).unwrap(),
        "list" => {
            let list = OrderList::new(
                OrderListId::from("scope-list"),
                order.instrument_id(),
                order.strategy_id(),
                vec![order.client_order_id()],
                UnixNanos::default(),
            );
            let cmd = SubmitOrderList::new(
                order.trader_id(),
                Some(*HYPERLIQUID_CLIENT_ID),
                order.strategy_id(),
                list,
                vec![order.init_event().clone()],
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            );
            client.submit_order_list(cmd).unwrap();
        }
        "modify" => client
            .modify_order(make_modify_cmd(&order, order.venue_order_id()))
            .unwrap(),
        "cancel" => client.cancel_order(cancel).unwrap(),
        "cancel_all" => client
            .cancel_all_orders(make_cancel_all_cmd(
                HYPERLIQUID_TEST_INSTRUMENT,
                OrderSide::Buy,
            ))
            .unwrap(),
        "batch_cancel" => {
            let cmd = BatchCancelOrders::new(
                order.trader_id(),
                Some(*HYPERLIQUID_CLIENT_ID),
                order.strategy_id(),
                order.instrument_id(),
                vec![cancel],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );
            client.batch_cancel_orders(cmd).unwrap();
        }
        _ => unreachable!(),
    }
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(event) => Some(event),
            _ => None,
        })
        .collect();

    if product == HyperliquidProductType::Spot {
        assert_eq!(events.len(), 1, "unexpected events: {events:?}");
        assert_eq!(events[0].event_type(), expected_event);
        assert!(
            events[0]
                .message()
                .unwrap()
                .contains("outside execution product scope")
        );
        assert_eq!(*state.exchange_request_count.lock().await, 0);
    } else {
        assert!(
            events
                .iter()
                .all(|event| event.event_type() != expected_event)
        );
        assert_eq!(*state.exchange_request_count.lock().await, 1);
    }
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        order.status()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_batch_cancel_keeps_allowed_entries() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Perp];
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let order = open_limit_order_in_cache(&cache, "O-SCOPE-ALLOWED", "900029");
    let excluded_id = ClientOrderId::from("O-SCOPE-EXCLUDED");
    let mut excluded = make_cancel_entry(excluded_id, VenueOrderId::from("101"));
    excluded.instrument_id = InstrumentId::from("20-YES-OUTCOME.HYPERLIQUID");
    let cmd = BatchCancelOrders::new(
        order.trader_id(),
        Some(*HYPERLIQUID_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        vec![
            excluded,
            make_cancel_entry(order.client_order_id(), VenueOrderId::from("900029")),
        ],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.batch_cancel_orders(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;

    let denied: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => Some(event),
            _ => None,
        })
        .collect();
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].client_order_id, excluded_id);
    assert!(denied[0].reason.contains("outside execution product scope"));
    assert_eq!(*state.exchange_request_count.lock().await, 1);
    let action = state.last_exchange_action.lock().await.clone().unwrap();
    assert_eq!(action["type"], "cancel");
    assert_eq!(action["cancels"].as_array().unwrap().len(), 1);
    assert_eq!(action["cancels"][0]["o"], 900_029);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_does_not_resolve_perp_as_spot() {
    let state = TestServerState::default();
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order("BTC", 101)]));
    *state.user_fills_response.lock().await = Some(json!([user_fill("BTC", 101)]));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Perp];
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    let spot = InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(InstrumentId::from("BTC-USDC-SPOT.HYPERLIQUID"))
            .raw_symbol(Symbol::from("BTC/USDC"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USDC())
            .price_precision(2)
            .size_precision(5)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    );
    client.on_instrument(spot);

    let error = client.generate_mass_status(None).await.unwrap_err();
    assert!(format!("{error:#}").contains("unresolved instrument BTC for order 101"));

    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(
        mass.position_reports().is_empty(),
        "Spot metadata must not explain Perp positions: {:?}",
        mass.position_reports()
    );
    assert!(
        !mass.reports_complete(),
        "missing Perp metadata must not become a complete empty snapshot"
    );
    assert!(mass.order_reports().is_empty());
    assert!(mass.fill_reports().is_empty());
    assert!(
        mass.position_reports().is_empty(),
        "Spot metadata must not explain Perp positions"
    );

    add_test_perp_instrument_to_cache(&cache);
    let perp_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    client.on_instrument(cache.borrow().instrument(&perp_id).unwrap().clone());
    *state.frontend_open_orders_response.lock().await = Some(json!([frontend_order("BTC", 101)]));
    let restored = client.generate_mass_status(None).await.unwrap().unwrap();
    let oid = VenueOrderId::from("101");

    assert!(restored.reports_complete());
    assert_eq!(restored.order_reports()[&oid].instrument_id, perp_id);
    assert_eq!(restored.fill_reports()[&oid][0].instrument_id, perp_id);
    assert!(restored.position_reports().contains_key(&perp_id));
}

#[rstest]
#[case::spot(HyperliquidProductType::Spot, "BTC/USDC")]
#[case::perp(HyperliquidProductType::Perp, "BTC")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_filters_live_and_reconnected_fills(
    #[case] product: HyperliquidProductType,
    #[case] allowed_coin: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product];
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) =
        registry.scope(|| create_test_execution_client_from_config(config));
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    let spot = InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(InstrumentId::from("BTC-USDC-SPOT.HYPERLIQUID"))
            .raw_symbol(Symbol::from("BTC/USDC"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USDC())
            .price_precision(2)
            .size_precision(5)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    );
    client.on_instrument(spot);
    client.start().unwrap();
    client.connect().await.unwrap();

    for cycle in 0..2 {
        if cycle == 1 {
            request_user_streams_reconnect(&registry).await;
        }
        wait_until_async(
            || async { state.ws_subscriptions.lock().await.len() == (cycle + 1) * 4 },
            Duration::from_secs(5),
        )
        .await;
        let oid = 100 + cycle as u64 * 100;
        state
            .stream_frames
            .send(json!({
                "channel": "user",
                "data": {"fills": [
                    user_fill("BTC", oid + 1),
                    user_fill("BTC/USDC", oid + 2),
                    user_fill(allowed_coin, oid + 3),
                ]},
            }))
            .unwrap();
        let fills = tokio::time::timeout(Duration::from_secs(5), async {
            let mut fills = Vec::new();

            loop {
                if let ExecutionEvent::Report(ExecutionReport::Fill(fill)) =
                    rx.recv().await.unwrap()
                {
                    let last = fill.venue_order_id == VenueOrderId::new((oid + 3).to_string());
                    fills.push(fill);

                    if last {
                        break fills;
                    }
                }
            }
        })
        .await
        .expect("the final in-scope fill must be delivered");
        assert_eq!(fills.len(), 2);

        for fill in fills {
            assert_eq!(
                HyperliquidProductType::from_symbol(fill.instrument_id.symbol.as_str()).unwrap(),
                product,
            );
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cloid_open("cloid_open")]
#[case::cached_oid_open("cached_oid_open")]
#[case::explicit_oid_status("explicit_oid_status")]
#[case::cached_oid_status("cached_oid_status")]
#[case::cloid_error_oid_status("cloid_error_oid_status")]
#[case::cloid_status("cloid_status")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_order_query_branches(
    #[case] branch: &str,
    #[values(false, true)] excluded: bool,
    #[values(false, true)] worker: bool,
) {
    let state = TestServerState::default();
    let coid = ClientOrderId::from("O-SCOPE-QUERY");
    let coin = if excluded { "vntls:TOKEN" } else { "BTC" };
    let mut row = frontend_order(coin, 101);
    if branch == "cloid_open" {
        row["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
    }
    let open = matches!(branch, "cloid_open" | "cached_oid_open");
    *state.frontend_open_orders_response.lock().await =
        Some(if open { json!([row]) } else { json!([]) });
    let mut closed = historical_order(coin, 101);
    closed["status"] = json!("canceled");
    *state.order_status_response.lock().await = Some(json!({"status": "order", "order": closed}));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Perp];
    config.max_retries = 0;
    config.outcome_settlement_poll_secs = 0;
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    if branch.starts_with("cached_oid") {
        let order = make_limit_order(coid.as_str());
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .add_venue_order_id(&coid, &VenueOrderId::from("101"), false)
            .unwrap();
    }

    if branch == "cloid_error_oid_status" {
        state
            .fail_frontend_open_orders_count
            .store(100, Ordering::Relaxed);
    }
    state.info_requests.lock().await.clear();
    let explicit = matches!(branch, "explicit_oid_status" | "cloid_error_oid_status");
    let mut cmd = make_status_report_cmd(Some(coid), explicit.then(|| VenueOrderId::from("101")));
    cmd.instrument_id = None;
    let result = generate_order_report(&client, &cmd, worker).await;
    if excluded {
        assert!(format!("{:#}", result.unwrap_err()).contains("outside execution product scope"));
    } else {
        let report = result.unwrap().unwrap();
        assert_eq!(
            report.instrument_id,
            InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT)
        );
        assert_eq!(report.venue_order_id, VenueOrderId::from("101"));
        assert_eq!(report.client_order_id, Some(coid));
        assert_eq!(
            report.order_status,
            if open {
                OrderStatus::Accepted
            } else {
                OrderStatus::Canceled
            }
        );
    }

    // An unusable open row leaves no venue order ID, so the lookup falls back to the cloid status
    let cloid_fallback = branch == "cloid_status" || (branch == "cloid_open" && excluded);
    let requests = state.info_requests.lock().await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["type"] == "orderStatus")
            .count(),
        usize::from(!open || cloid_fallback)
    );

    let status_oid = if cloid_fallback {
        json!(Cloid::from_client_order_id(coid).to_hex())
    } else {
        json!(101)
    };

    assert!(
        requests
            .iter()
            .filter(|r| r["type"] == "orderStatus")
            .all(|r| r["oid"] == status_oid)
    );
    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::missing(false)]
#[case::transport_error(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_cloid_without_oid(
    #[case] transport_error: bool,
    #[values(false, true)] worker: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Perp];
    config.max_retries = 0;
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();
    if transport_error {
        state
            .fail_frontend_open_orders_count
            .store(100, Ordering::Relaxed);
    }

    let coid = ClientOrderId::from("O-NO-OID");
    let mut cmd = make_status_report_cmd(Some(coid), None);
    cmd.instrument_id = None;
    let result = generate_order_report(&client, &cmd, worker).await;
    if transport_error {
        assert!(format!("{:#}", result.unwrap_err()).contains("cloid lookup failed"));
    } else {
        assert!(result.unwrap().is_none());
    }

    let requests = state.info_requests.lock().await;
    let status_requests: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "orderStatus")
        .collect();
    assert_eq!(status_requests.len(), 1);
    assert_eq!(
        status_requests[0]["oid"],
        json!(Cloid::from_client_order_id(coid).to_hex())
    );
    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::outcome(HyperliquidProductType::Outcome, true)]
#[case::spot(HyperliquidProductType::Spot, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_outcome_settlement_poll(
    #[case] product: HyperliquidProductType,
    #[case] enabled: bool,
) {
    let state = TestServerState::default();
    let mut meta = load_json("http_outcome_meta.json");
    meta["questions"] = json!([{
        "question": 1, "name": "settled", "description": "",
        "namedOutcomes": [1], "settledNamedOutcomes": [1],
    }]);
    *state.outcome_meta_response.lock().await = Some(meta);
    *state.spot_clearinghouse_response.lock().await = Some(json!({"balances": [
        {"coin": "+10", "token": 100_000_010, "total": "2", "hold": "0", "entryNtl": "1"},
    ]}));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product];
    config.outcome_settlement_poll_secs = 1;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let baseline = state
        .info_requests
        .lock()
        .await
        .iter()
        .filter(|r| r["type"] == "outcomeMeta")
        .count();
    let fill = tokio::time::timeout(
        Duration::from_millis(if enabled { 5000 } else { 2100 }),
        async {
            loop {
                if let ExecutionEvent::Report(ExecutionReport::Fill(fill)) =
                    rx.recv().await.unwrap()
                {
                    break fill;
                }
            }
        },
    )
    .await;

    if enabled {
        let fill = fill.expect("Outcome-enabled polling must dispatch a settlement fill");
        assert_eq!(
            fill.instrument_id,
            InstrumentId::from("1-YES-OUTCOME.HYPERLIQUID")
        );
        assert_eq!(fill.last_qty, Quantity::from("2"));
        assert_eq!(fill.last_px, Price::from("1"));
        assert_eq!(fill.order_side, OrderSide::Sell);
        wait_until_async(
            || async {
                state
                    .info_requests
                    .lock()
                    .await
                    .iter()
                    .filter(|r| r["type"] == "outcomeMeta")
                    .count()
                    >= baseline + 3
            },
            Duration::from_secs(5),
        )
        .await;
    } else {
        assert!(
            fill.is_err(),
            "Spot-only must not dispatch outcome settlements"
        );
    }
    client.disconnect().await.unwrap();

    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::Fill(_))
        ));
    }
    let count = state
        .info_requests
        .lock()
        .await
        .iter()
        .filter(|r| r["type"] == "outcomeMeta")
        .count();
    if enabled {
        assert!(count >= baseline + 3);
    } else {
        assert_eq!(
            count, baseline,
            "Spot-only must not start the settlement poll"
        );
    }
}

#[rstest]
#[case::perp(HyperliquidProductType::Perp, true)]
#[case::spot(HyperliquidProductType::Spot, false)]
#[case::outcome(HyperliquidProductType::Outcome, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_hip3_commands_and_reports(
    #[case] product: HyperliquidProductType,
    #[case] allowed: bool,
) {
    let state = TestServerState::default();
    *state.all_perp_metas_response.lock().await =
        Some(perp_metas([builder_perp_meta("xyz", &["ONE"])]));
    *state.historical_orders_response.lock().await =
        Some(json!([historical_order("xyz:ONE", 8001)]));
    *state.user_fills_response.lock().await = Some(json!([user_fill("xyz:ONE", 8001)]));
    state
        .frontend_open_orders_dex_responses
        .lock()
        .await
        .insert("xyz".into(), json!([frontend_order("xyz:ONE", 9001)]));
    state
        .perp_clearinghouse_dex_responses
        .lock()
        .await
        .insert("xyz".into(), clearinghouse_position("xyz:ONE"));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product];
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let id = InstrumentId::from("xyz:ONE-USD-PERP.HYPERLIQUID");
    let order = make_limit_order_on_instrument("O-HIP3-SCOPE", id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client.submit_order(make_submit_cmd(&order)).unwrap();
    wait_until_async(
        || async { client.pending_tasks_all_finished() },
        Duration::from_secs(5),
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(
        *state.exchange_request_count.lock().await,
        usize::from(allowed)
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Denied(_))))
            .count(),
        usize::from(!allowed)
    );

    if allowed {
        let action = state.last_exchange_action.lock().await.clone().unwrap();
        assert_eq!(action["orders"][0]["a"], 110_000);
    }
    let mut cmd = make_status_report_cmd(None, Some(VenueOrderId::from("8001")));
    cmd.instrument_id = None;
    let mut closed = historical_order("xyz:ONE", 8001);
    closed["status"] = json!("canceled");
    *state.order_status_response.lock().await = Some(json!({"status": "order", "order": closed}));
    let report = generate_order_report(&client, &cmd, false).await;
    if allowed {
        assert_eq!(report.unwrap().unwrap().instrument_id, id);
    } else {
        assert!(format!("{:#}", report.unwrap_err()).contains("outside execution product scope"));
    }
    state.info_requests.lock().await.clear();
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    assert!(mass.reports_complete());
    assert_eq!(mass.order_reports().len(), if allowed { 2 } else { 0 });
    assert_eq!(mass.fill_reports().len(), usize::from(allowed));
    assert_eq!(mass.position_reports().len(), usize::from(allowed));
    for report in mass.order_reports().values() {
        assert_eq!(report.instrument_id, id);
    }

    for reports in mass.fill_reports().values() {
        for report in reports {
            assert_eq!(report.instrument_id, id);
        }
    }

    if allowed {
        assert!(mass.position_reports().contains_key(&id));
    }
    assert_eq!(
        state
            .info_requests
            .lock()
            .await
            .iter()
            .filter(|r| r.get("dex") == Some(&json!("xyz")))
            .count(),
        if allowed { 2 } else { 0 }
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::excluded_cloid(false)]
#[case::unavailable_cloid(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_execution_product_scope_failed_cloid_is_not_absence(
    #[case] unavailable: bool,
    #[values(false, true)] worker: bool,
) {
    let state = TestServerState::default();
    let coid = ClientOrderId::from("O-SCOPE-CLOID-FALLBACK");
    let mut row = frontend_order("vntls:TOKEN", 101);
    row["cloid"] = json!(Cloid::from_client_order_id(coid).to_hex());
    *state.frontend_open_orders_response.lock().await = Some(json!([row]));
    *state.order_status_response.lock().await = Some(json!({"status": "unknownOid"}));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![HyperliquidProductType::Perp];
    config.max_retries = 0;
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    if unavailable {
        state
            .fail_frontend_open_orders_count
            .store(100, Ordering::Relaxed);
    }
    let mut cmd = make_status_report_cmd(Some(coid), Some(VenueOrderId::from("102")));
    cmd.instrument_id = None;
    let e = generate_order_report(&client, &cmd, worker)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains(if unavailable {
        "cloid lookup failed"
    } else {
        "outside execution product scope"
    }));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_perp_dexes_scope_treats_excluded_dex_as_outside_report_coverage() {
    let state = TestServerState::default();
    *state.all_perp_metas_response.lock().await = Some(perp_metas([
        builder_perp_meta("flx", &["TEST"]),
        builder_perp_meta("xyz", &["ONE"]),
    ]));
    let default_id = InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT);
    let allowed_builder_id = InstrumentId::from("xyz:ONE-USD-PERP.HYPERLIQUID");
    let excluded_builder_id = InstrumentId::from("flx:TEST-USD-PERP.HYPERLIQUID");
    *state.perp_clearinghouse_response.lock().await = Some(json!({"assetPositions": []}));
    *state.historical_orders_response.lock().await =
        Some(json!([historical_order("flx:TEST", 900_100)]));
    state
        .perp_clearinghouse_dex_responses
        .lock()
        .await
        .insert("flx".to_string(), clearinghouse_position("flx:TEST"));

    let addr = start_mock_server(state.clone()).await;
    let excluded_instrument = InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(excluded_builder_id)
            .raw_symbol(Symbol::new("flx:TEST"))
            .base_currency(Currency::new("TEST", 8, 0, "TEST", CurrencyType::Crypto))
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USDC())
            .is_inverse(false)
            .price_precision(2)
            .size_precision(5)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    );
    // First establish a cached position on `flx:TEST` using an unrestricted client
    let (mut original, _orig_rx, cache) = create_test_execution_client(addr);
    add_test_perp_instrument_to_cache(&cache);
    cache
        .borrow_mut()
        .add_instrument(excluded_instrument.clone())
        .unwrap();
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    original.connect().await.unwrap();
    let initial_mass = original.generate_mass_status(None).await.unwrap().unwrap();
    assert!(
        initial_mass
            .position_reports()
            .contains_key(&excluded_builder_id)
    );
    original.disconnect().await.unwrap();

    // Now simulate an excluded builder-dex order and covered default-dex order in cache
    let excluded_order_id = ClientOrderId::from("O-EXCLUDED-DEX");
    let mut excluded_accepted =
        make_limit_order_on_instrument(excluded_order_id.as_str(), excluded_builder_id);
    excluded_accepted
        .apply(OrderEventAny::Accepted(OrderAccepted::new(
            excluded_accepted.trader_id(),
            excluded_accepted.strategy_id(),
            excluded_accepted.instrument_id(),
            excluded_accepted.client_order_id(),
            VenueOrderId::from("900101"),
            AccountId::from("HYPERLIQUID-001"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        )))
        .unwrap();

    let covered_order = query_recovery_order();
    let covered_order_id = covered_order.client_order_id();
    let covered_oid = covered_order.venue_order_id().unwrap();
    *state.frontend_open_orders_response.lock().await = Some(json!([]));
    let mut closed_btc = historical_order("BTC", covered_oid.as_str().parse().unwrap());
    closed_btc["order"]["limitPx"] = json!("92000.00");
    closed_btc["order"]["sz"] = json!("0.001");
    closed_btc["order"]["origSz"] = json!("0.001");
    closed_btc["status"] = json!("canceled");
    *state.order_status_response.lock().await =
        Some(json!({"status": "order", "order": closed_btc}));

    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(vec!["xyz".to_string()]);
    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        *HYPERLIQUID_CLIENT_ID,
        *HYPERLIQUID_VENUE,
        OmsType::Netting,
        AccountId::from("HYPERLIQUID-001"),
        AccountType::Margin,
        None,
        cache.clone(),
    );
    let mut client = HyperliquidExecutionClient::new(core, config).unwrap();
    client.on_instrument(cache.borrow().instrument(&default_id).unwrap().clone());
    client.on_instrument(excluded_instrument);

    assert!(client.supports_order_status_query(default_id));
    assert!(client.supports_order_status_query(allowed_builder_id));
    assert!(!client.supports_order_status_query(excluded_builder_id));
    assert!(client.provides_bulk_position_coverage(default_id));
    assert!(client.provides_bulk_position_coverage(allowed_builder_id));
    assert!(!client.provides_bulk_position_coverage(excluded_builder_id));

    {
        let mut cache_mut = cache.borrow_mut();
        cache_mut
            .add_order(excluded_accepted, None, Some(*HYPERLIQUID_CLIENT_ID), false)
            .unwrap();
        cache_mut
            .add_order(covered_order, None, Some(*HYPERLIQUID_CLIENT_ID), false)
            .unwrap();
        cache_mut.build_index();
    }

    let scoped_mass = client.generate_mass_status(None).await.unwrap().unwrap();
    assert!(
        !scoped_mass
            .position_reports()
            .contains_key(&excluded_builder_id)
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);
    let mut manager = ExecutionManager::new(
        clock,
        cache.clone(),
        ExecutionManagerConfig {
            open_check_open_only: false,
            open_check_lookback_mins: None,
            open_check_missing_retries: 1,
            max_single_order_queries_per_cycle: 1,
            single_order_query_delay_ms: 0,
            ..Default::default()
        },
    )
    .unwrap();

    // Seed initial position in cache and check bulk position coverage
    manager.reconcile_execution_mass_status(&initial_mass, &engine);
    assert_eq!(
        cache
            .borrow()
            .positions_open(None, Some(&excluded_builder_id), None, None, None)
            .len(),
        1
    );

    let pos_check =
        manager.prepare_position_report_check(UUID4::new(), &engine.borrow().get_all_clients());
    let pos_key = (excluded_builder_id, AccountId::from("HYPERLIQUID-001"));
    assert!(matches!(
        pos_check.client_coverage.get(&pos_key),
        Some(ReportClientCoverage::Unavailable(_))
    ));
    manager.reconcile_execution_mass_status(&scoped_mass, &engine);
    assert_eq!(
        cache
            .borrow()
            .positions_open(None, Some(&excluded_builder_id), None, None, None)
            .len(),
        1
    );

    // Periodic open-order check: excluded dex order must spend 0 retries/query budget,
    // leaving the single targeted query slot for the covered default-dex order
    let mut engine = engine.into_inner();
    state.info_requests.lock().await.clear();
    let events = manager.check_open_orders(&engine.get_all_clients()).await;
    for event in &events {
        engine.process(event);
    }

    assert_eq!(
        events.len(),
        1,
        "expected only covered order event: {events:?}"
    );
    assert!(matches!(
        &events[0],
        OrderEventAny::Canceled(canceled) if canceled.client_order_id == covered_order_id
    ));
    assert_eq!(manager.recon_check_retry_count(&excluded_order_id), 0);
    assert_eq!(
        cache.borrow().order(&excluded_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        cache.borrow().order(&covered_order_id).unwrap().status(),
        OrderStatus::Canceled
    );

    let requests = state.info_requests.lock().await;
    let status_oids: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "orderStatus")
        .map(|r| r["oid"].clone())
        .collect();
    assert_eq!(
        status_oids,
        vec![json!(covered_oid.as_str().parse::<u64>().unwrap())]
    );
    assert!(!requests.iter().any(|r| r.get("dex") == Some(&json!("flx"))));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_ignores_invalid_excluded_dex_history() {
    let state = TestServerState::default();
    let mut bad_excluded_fill = user_fill("flx:TEST", 2_001);
    bad_excluded_fill["fee"] = json!("not-a-decimal");
    *state.user_fills_response.lock().await =
        Some(json!([bad_excluded_fill, user_fill("BTC", 1_001)]));

    let mut bad_excluded_order = historical_order("flx:TEST", 2_001);
    bad_excluded_order["order"]["sz"] = json!("not-a-decimal");
    *state.historical_orders_response.lock().await =
        Some(json!([bad_excluded_order, historical_order("BTC", 1_001)]));
    *state.perp_clearinghouse_response.lock().await = Some(clearinghouse_position("BTC"));

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(Vec::new());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let requests = state.info_requests.lock().await.clone();

    assert!(mass.reports_complete());
    assert!(
        mass.order_reports()
            .contains_key(&VenueOrderId::from("1001"))
    );
    assert!(
        !mass
            .order_reports()
            .contains_key(&VenueOrderId::from("2001"))
    );
    assert!(
        mass.fill_reports()
            .contains_key(&VenueOrderId::from("1001"))
    );
    assert!(
        !mass
            .fill_reports()
            .contains_key(&VenueOrderId::from("2001"))
    );
    assert!(
        mass.position_reports()
            .contains_key(&InstrumentId::from(HYPERLIQUID_TEST_INSTRUMENT))
    );
    assert!(!requests.iter().any(|r| r.get("dex") == Some(&json!("flx"))));
}

#[rstest]
#[case::historical_orders(true)]
#[case::user_fills(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_preserves_cap_detection_with_excluded_dex_rows(
    #[case] saturate_historical_orders: bool,
) {
    let state = TestServerState::default();
    let oldest_excluded_ms = 1_699_999_000_000_u64;

    if saturate_historical_orders {
        let mut rows: Vec<Value> = (0..1_999)
            .map(|oid| {
                let mut row = historical_order("flx:TEST", oid);
                row["order"]["sz"] = json!("not-a-decimal");
                row
            })
            .collect();
        rows.push(historical_order("BTC", 1_001));
        *state.historical_orders_response.lock().await = Some(Value::Array(rows));
        *state.user_fills_response.lock().await = Some(json!([user_fill("BTC", 1_001)]));
    } else {
        let mut fills: Vec<Value> = (0..1_999)
            .map(|oid| {
                let mut fill = user_fill("flx:TEST", oid);
                fill["fee"] = json!("not-a-decimal");
                if oid == 0 {
                    fill["time"] = json!(oldest_excluded_ms);
                }
                fill
            })
            .collect();
        fills.push(user_fill("BTC", 1_001));
        *state.user_fills_response.lock().await = Some(Value::Array(fills));
        *state.historical_orders_response.lock().await =
            Some(json!([historical_order("BTC", 1_001)]));
    }

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(Vec::new());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();
    state.info_requests.lock().await.clear();

    let mass = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("mass status payload");
    let requests = state.info_requests.lock().await.clone();

    assert!(
        !requests
            .iter()
            .any(|request| request.get("type") == Some(&json!("perpDexs")))
    );
    assert!(!requests.iter().any(|r| r.get("dex") == Some(&json!("flx"))));
    assert!(!mass.reports_complete());
    assert!(
        mass.order_reports()
            .contains_key(&VenueOrderId::from("1001"))
    );

    if !saturate_historical_orders {
        assert_eq!(
            mass.lookback_start(),
            Some(UnixNanos::from(oldest_excluded_ms * 1_000_000))
        );
    }
}

#[rstest]
#[case::default_dex_bad_fill_fee(Vec::new(), "BTC", true, false, false)]
#[case::allowed_dex_bad_fill_fee(vec!["xyz".to_string()], "xyz:ONE", true, false, false)]
#[case::default_dex_bad_order_sz(Vec::new(), "BTC", false, true, false)]
#[case::missing_coin_fill(Vec::new(), "BTC", true, false, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_validates_in_scope_and_unidentifiable_history(
    #[case] perp_dexes: Vec<String>,
    #[case] coin: &str,
    #[case] corrupt_fill: bool,
    #[case] corrupt_order: bool,
    #[case] remove_fill_coin: bool,
) {
    let state = TestServerState::default();
    *state.all_perp_metas_response.lock().await =
        Some(perp_metas([builder_perp_meta("xyz", &["ONE"])]));
    *state.perp_dexs_response.lock().await = Some(json!([null, {"name": "xyz"}]));
    let mut fill = user_fill(coin, 1_001);
    if corrupt_fill {
        fill["fee"] = json!("not-a-decimal");
    }

    if remove_fill_coin {
        fill.as_object_mut().unwrap().remove("coin");
    }
    *state.user_fills_response.lock().await = Some(json!([fill]));

    let mut order = historical_order(coin, 1_001);
    if corrupt_order {
        order["order"]["sz"] = json!("not-a-decimal");
    }
    *state.historical_orders_response.lock().await = Some(json!([order]));

    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.perp_dexes = Some(perp_dexes);
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_perp_instrument_to_cache(&cache);
    add_test_account_to_cache(&cache, AccountId::from("HYPERLIQUID-001"));
    client.connect().await.unwrap();

    assert!(client.generate_mass_status(None).await.is_err());
}
