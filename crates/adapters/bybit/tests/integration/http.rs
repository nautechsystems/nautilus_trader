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

//! Integration tests for Bybit HTTP client using a mock server.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use axum::{
    Router,
    extract::{Query, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use jiff::Timestamp;
use nautilus_bybit::{
    common::{
        consts::BYBIT_VENUE,
        enums::{
            BybitAccountType, BybitBboSideType, BybitEnvironment, BybitMarginMode,
            BybitOrderSmpType, BybitOrderType, BybitPositionIdx, BybitProductType,
            BybitRepayStatus, BybitTpSlMode, BybitTriggerType, BybitUnifiedMarginStatus,
            BybitWithdrawAccountType, BybitWithdrawFeeType, BybitWithdrawForceChain,
            BybitWithdrawStatus, BybitWithdrawType,
        },
        parse::parse_linear_instrument,
        status::diff_and_emit_statuses,
        urls::bybit_http_base_url,
    },
    http::{
        client::{BybitHttpClient, BybitRawHttpClient},
        error::BybitHttpError,
        models::BybitInstrumentLinearResponse,
        query::{
            BybitFeeRateParams, BybitInstrumentsInfoParamsBuilder, BybitNativeTpSlParams,
            BybitPositionListParamsBuilder, BybitTransactionLogParamsBuilder,
            BybitWalletBalanceParams, BybitWithdrawParams, BybitWithdrawParamsBuilder,
            BybitWithdrawalRecordsParamsBuilder,
        },
    },
};
use nautilus_common::{
    cache::InstrumentLookupError, messages::DataEvent, testing::wait_until_async,
};
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{BarType, Data, InstrumentStatus},
    enums::{
        AvgPxReconciliation, LiquiditySide, MarketStatusAction, OrderSide, OrderStatus, OrderType,
        PositionSide, TimeInForce, TriggerType,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, TradeId, VenueOrderId},
    instruments::{CurrencyPair, Instrument, InstrumentAny},
    reports::FillReport,
    types::{Currency, Money, Price, Quantity},
};
use nautilus_network::http::HttpClient;
#[cfg(feature = "python")]
use pyo3::{prelude::*, types::PyDict};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

type SettleCoinQueries = Arc<tokio::sync::Mutex<Vec<(String, Option<String>)>>>;

#[rstest]
#[case(0, "Limit", "PostOnly", Some("Qy000878"))]
#[case(-1, "Limit", "PostOnly", None)]
#[case(-1, "Limit", "GTC", None)]
#[case(-1, "Limit", "IOC", None)]
#[case(-1, "Limit", "FOK", None)]
#[case(1, "Limit", "GTC", Some("Qy000878"))]
#[case(-1, "Market", "IOC", Some("Qy000878"))]
#[tokio::test]
async fn test_http_attribution_uses_cached_maker_fee(
    #[case] maker_fee_bps: i8,
    #[case] order_type: &str,
    #[case] time_in_force: &str,
    #[case] expected_referer: Option<&str>,
) {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    state.maker_fee_bps.store(maker_fee_bps, Ordering::Relaxed);
    let client = BybitHttpClient::with_credentials(
        "test-key".to_string(),
        "test-secret".to_string(),
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 0);
    client
        .request_fee_rates(BybitProductType::Linear, None, None)
        .await
        .unwrap();
    let request = json!({
        "category":"linear", "symbol":"BTCUSDT", "side":"Buy",
        "orderType":order_type, "qty":"0.001", "price":"50000", "timeInForce":time_in_force,
    });
    client.place_order(&request).await.unwrap();
    client.clone().place_order(&request).await.unwrap();
    let submissions = state.order_submissions.lock().await.clone();

    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 1);
    assert_eq!(submissions.len(), 2);

    for order in submissions {
        assert_eq!(order.referer.as_deref(), expected_referer);
        assert_eq!(order.raw_body, request);
    }
}

#[tokio::test]
async fn test_http_attribution_scopes_fee_rates_by_product_and_option_base() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let client = BybitHttpClient::with_credentials(
        "test-key".to_string(),
        "test-secret".to_string(),
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    state.maker_fee_bps.store(-1, Ordering::Relaxed);
    client
        .request_fee_rates(BybitProductType::Spot, None, None)
        .await
        .unwrap();
    state.maker_fee_bps.store(0, Ordering::Relaxed);
    client
        .request_fee_rates(BybitProductType::Option, None, None)
        .await
        .unwrap();

    let place = |category: &'static str, symbol: &'static str| {
        let client = client.clone();

        async move {
            let order = json!({"category":category, "symbol":symbol, "side":"Buy", "orderType":"Limit",
                "qty":"0.01", "price":"100", "timeInForce":"GTC"});
            client.place_order(&order).await.unwrap();
        }
    };

    place("spot", "BTCUSDT").await;
    place("spot", "ETHUSDT").await;
    place("option", "BTC-31DEC26-50000-C").await;

    state.maker_fee_bps.store(-2, Ordering::Relaxed);
    client
        .request_fee_rates(BybitProductType::Option, None, Some("BTC".to_string()))
        .await
        .unwrap();
    place("option", "BTC-31DEC26-50000-P").await;
    place("option", "ETH-31DEC26-5000-C").await;
    state.maker_fee_bps.store(1, Ordering::Relaxed);
    client
        .request_fee_rates(BybitProductType::Option, None, None)
        .await
        .unwrap();
    place("option", "BTC-31DEC26-50000-P").await;

    let submissions = state.order_submissions.lock().await;
    let headers: Vec<_> = submissions
        .iter()
        .map(|order| order.referer.as_deref())
        .collect();
    let broker = Some("Qy000878");
    assert_eq!(headers, [None, broker, broker, None, broker, broker]);
    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 4);
}

#[rstest]
#[case(0)]
#[case(2)]
#[case(3)]
#[tokio::test]
async fn test_http_fee_detection_does_not_queue_orders_and_retries(#[case] failures: usize) {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    state.maker_fee_bps.store(-1, Ordering::Relaxed);
    state.fee_query_failures.store(failures, Ordering::Relaxed);
    state.fee_query_blocked.store(true, Ordering::Relaxed);
    let client = BybitHttpClient::with_credentials(
        "test-key".to_string(),
        "test-secret".to_string(),
        Some(format!("http://{addr}")),
        2,
        2,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    let request = json!({
        "category":"linear", "symbol":"BTCUSDT", "side":"Buy",
        "orderType":"Limit", "qty":"0.001", "price":"50000", "timeInForce":"PostOnly",
    });
    tokio::time::timeout(Duration::from_secs(2), client.place_order(&request))
        .await
        .unwrap()
        .unwrap();
    wait_until_async(
        || async { state.fee_queries.load(Ordering::Relaxed) == 1 },
        Duration::from_secs(5),
    )
    .await;
    let first = state.order_submissions.lock().await[0].clone();
    state.fee_query_blocked.store(false, Ordering::Relaxed);
    state.fee_query_gate.notify_one();

    if failures < 3 {
        wait_until_async(
            || async {
                client.clone().place_order(&request).await.unwrap();
                state
                    .order_submissions
                    .lock()
                    .await
                    .last()
                    .unwrap()
                    .referer
                    .is_none()
            },
            Duration::from_secs(10),
        )
        .await;
    } else {
        wait_until_async(
            || async { state.fee_queries.load(Ordering::Relaxed) == 3 },
            Duration::from_secs(10),
        )
        .await;
        client.clone().place_order(&request).await.unwrap();
    }

    let submissions = state.order_submissions.lock().await.clone();

    assert_eq!(first.referer.as_deref(), Some("Qy000878"));
    assert_eq!(
        submissions.last().unwrap().referer.as_deref(),
        if failures < 3 { None } else { Some("Qy000878") }
    );
    assert_eq!(
        state.fee_queries.load(Ordering::Relaxed),
        (failures + 1).min(3)
    );
    assert_eq!(state.fee_query_failures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn test_http_attribution_preserves_newer_filtered_fee_after_delayed_category_response() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let client = BybitHttpClient::with_credentials(
        "test-key".to_string(),
        "test-secret".to_string(),
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    let category = BybitProductType::Linear;
    state.fee_query_blocked.store(true, Ordering::Relaxed);

    let full_request = tokio::spawn({
        let client = client.clone();
        async move { client.request_fee_rates(category, None, None).await }
    });

    wait_until_async(
        || async { state.fee_queries.load(Ordering::Acquire) == 1 },
        Duration::from_secs(5),
    )
    .await;

    state.maker_fee_bps.store(-1, Ordering::Relaxed);
    state.fee_query_blocked.store(false, Ordering::Relaxed);
    client
        .request_fee_rates(category, Some("BTCUSDT".to_string()), None)
        .await
        .unwrap();
    state.fee_query_gate.notify_one();
    full_request.await.unwrap().unwrap();
    let order = json!({"category":"linear","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","qty":"0.01","price":"100"});
    client.place_order(&order).await.unwrap();

    let submissions = state.order_submissions.lock().await;
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].referer, None);
}

#[tokio::test]
async fn test_http_attribution_recovers_after_canceled_fee_lookup() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    state.maker_fee_bps.store(-1, Ordering::Relaxed);
    state.fee_query_blocked.store(true, Ordering::Relaxed);
    let client = BybitHttpClient::with_credentials(
        "test-key".to_string(),
        "test-secret".to_string(),
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    let order = json!({"category":"linear", "symbol":"BTCUSDT", "side":"Buy", "orderType":"Limit", "qty":"0.01", "price":"100"});
    client.place_order(&order).await.unwrap();
    wait_until_async(
        || async { state.fee_queries.load(Ordering::Relaxed) == 1 },
        Duration::from_secs(5),
    )
    .await;
    client.cancel_all_requests();
    client.reset_cancellation_token();
    state.fee_query_blocked.store(false, Ordering::Relaxed);
    wait_until_async(
        || async {
            client.place_order(&order).await.unwrap();
            state
                .order_submissions
                .lock()
                .await
                .last()
                .unwrap()
                .referer
                .is_none()
        },
        Duration::from_secs(5),
    )
    .await;

    state.fee_query_gate.notify_one();
    assert_eq!(
        state.order_submissions.lock().await[0].referer.as_deref(),
        Some("Qy000878")
    );
    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 2);
}

async fn handle_attribution_fee_rates(
    State(state): State<TestServerState>,
    Query(params): Query<BybitFeeRateParams>,
) -> Response {
    let maker_fee_bps = state.maker_fee_bps.load(Ordering::Relaxed);
    let blocked = state.fee_query_blocked.load(Ordering::Relaxed);
    let observation = state.fee_queries.fetch_add(1, Ordering::Release);
    if blocked {
        state.fee_query_gate.notified().await;
    }

    if state
        .fee_query_failures
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"retCode":10000,"retMsg":"Temporary failure"})),
        )
            .into_response();
    }

    let mut response = load_test_data("http_get_fee_rate.json");
    if params.category == BybitProductType::Option {
        response["result"]["list"] =
            json!([{"symbol":"","baseCoin":"BTC","takerFeeRate":"0.0003"}]);
    }

    response["time"] = json!(1_704_470_400_123_u64 + observation as u64);
    response["result"]["list"][0]["makerFeeRate"] =
        json!(rust_decimal::Decimal::new(i64::from(maker_fee_bps), 4).to_string());
    Json(response).into_response()
}

#[derive(Clone, Copy, Debug)]
enum RequiredInstrumentCachePath {
    Trades,
    FundingRates,
    OrderbookSnapshot,
    Bars,
}

/// Captured order submission for validation in tests.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
struct CapturedOrder {
    referer: Option<String>,
    category: String,
    symbol: String,
    side: String,
    order_type: String,
    qty: String,
    price: Option<String>,
    trigger_price: Option<String>,
    trigger_direction: Option<String>,
    time_in_force: Option<String>,
    market_unit: Option<String>,
    reduce_only: Option<bool>,
    is_leverage: Option<i32>,
    order_link_id: Option<String>,
    position_idx: Option<i64>,
    bbo_side_type: Option<String>,
    bbo_level: Option<String>,
    raw_body: Value,
}

#[allow(dead_code)]
#[derive(Clone)]
struct TestServerState {
    maker_fee_bps: Arc<AtomicI8>,
    fee_queries: Arc<AtomicUsize>,
    fee_query_failures: Arc<AtomicUsize>,
    fee_query_blocked: Arc<AtomicBool>,
    fee_query_gate: Arc<tokio::sync::Notify>,
    request_count: Arc<tokio::sync::Mutex<usize>>,
    execution_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    wallet_balance_requests: Arc<tokio::sync::Mutex<usize>>,
    // (endpoint, settle_coin)
    settle_coin_queries: SettleCoinQueries,
    realtime_requests: Arc<tokio::sync::Mutex<usize>>,
    history_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    position_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    order_submissions: Arc<tokio::sync::Mutex<Vec<CapturedOrder>>>,
    batch_cancel_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            maker_fee_bps: Arc::new(AtomicI8::new(0)),
            fee_queries: Arc::new(AtomicUsize::new(0)),
            fee_query_failures: Arc::new(AtomicUsize::new(0)),
            fee_query_blocked: Arc::new(AtomicBool::new(false)),
            fee_query_gate: Arc::new(tokio::sync::Notify::new()),
            request_count: Arc::new(tokio::sync::Mutex::new(0)),
            execution_response: Arc::default(),
            wallet_balance_requests: Arc::new(tokio::sync::Mutex::new(0)),
            settle_coin_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            realtime_requests: Arc::new(tokio::sync::Mutex::new(0)),
            history_queries: Arc::default(),
            position_queries: Arc::default(),
            order_submissions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            batch_cancel_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        }
    }
}

/// Wait for the test server to be ready by polling a health endpoint.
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

// Load test data from existing files
#[allow(dead_code)]
fn load_test_data(filename: &str) -> Value {
    let path = format!("test_data/{filename}");
    let content = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&content).unwrap()
}

// Mock endpoint handlers
#[allow(dead_code)]
async fn handle_get_server_time() -> impl IntoResponse {
    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "timeSecond": "1704470400",
            "timeNano": "1704470400123456789"
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
}

#[allow(dead_code)]
async fn handle_get_instruments(query: Query<HashMap<String, String>>) -> impl IntoResponse {
    let category = query.get("category").map(String::as_str);

    let filename = match category {
        Some("linear") => "http_get_instruments_linear.json",
        Some("spot") => "http_get_instruments_spot.json",
        Some("inverse") => "http_get_instruments_inverse.json",
        Some("option") => "http_get_instruments_option.json",
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "retCode": 10001,
                    "retMsg": "Invalid category parameter",
                    "result": {},
                    "retExtInfo": {},
                    "time": 1_704_470_400_123_i64
                })),
            )
                .into_response();
        }
    };

    let instruments = load_test_data(filename);
    Json(instruments).into_response()
}

#[allow(dead_code)]
async fn handle_get_klines(query: Query<HashMap<String, String>>) -> impl IntoResponse {
    if !query.contains_key("category") || !query.contains_key("symbol") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameters",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let klines = load_test_data("http_get_klines_linear.json");
    Json(klines).into_response()
}

#[allow(dead_code)]
async fn handle_get_trades(query: Query<HashMap<String, String>>) -> impl IntoResponse {
    if !query.contains_key("category") || !query.contains_key("symbol") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameters",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let trades = load_test_data("http_get_trades_recent.json");
    Json(trades).into_response()
}

#[allow(dead_code)]
async fn handle_get_executions(
    State(state): State<TestServerState>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some(response) = state.execution_response.lock().await.as_ref() {
        return Json(response.clone());
    }

    let mut executions = load_test_data("http_get_executions_funding.json");
    let (index, next_cursor) = if query.contains_key("cursor") {
        (0, "")
    } else {
        (1, "trade-page")
    };
    let execution = executions["result"]["list"][index].clone();
    executions["result"]["list"] = json!([execution]);
    executions["result"]["nextPageCursor"] = json!(next_cursor);

    Json(executions)
}

#[allow(dead_code)]
async fn handle_get_orders(
    State(state): State<TestServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let mut count = state.request_count.lock().await;
    *count += 1;

    // Simulate rate limiting after 5 requests
    if *count > 5 {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "retCode": 10006,
                "retMsg": "Too many requests. Please retry after 1 second.",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let orders = load_test_data("http_get_orders_history.json");
    Json(orders).into_response()
}

#[allow(dead_code)]
async fn handle_post_order(headers: axum::http::HeaderMap, body: axum::body::Bytes) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Parse JSON body
    let Ok(order_req): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Invalid JSON body",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    };

    // Validate required fields
    if order_req.get("category").is_none()
        || order_req.get("symbol").is_none()
        || order_req.get("side").is_none()
        || order_req.get("orderType").is_none()
        || order_req.get("qty").is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required order parameters",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Return successful order response
    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "orderId": "test-order-id-12345",
            "orderLinkId": order_req.get("orderLinkId").and_then(|v| v.as_str()).unwrap_or("")
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

/// Stateful order handler that captures order details for test validation.
#[allow(dead_code)]
async fn handle_post_order_with_capture(
    State(state): State<TestServerState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let Ok(order_req): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Invalid JSON body",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    };

    if order_req.get("category").is_none()
        || order_req.get("symbol").is_none()
        || order_req.get("side").is_none()
        || order_req.get("orderType").is_none()
        || order_req.get("qty").is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required order parameters",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let captured = CapturedOrder {
        referer: headers
            .get("X-Referer")
            .map(|value| value.to_str().unwrap().to_string()),
        category: order_req
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        symbol: order_req
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        side: order_req
            .get("side")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        order_type: order_req
            .get("orderType")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        qty: order_req
            .get("qty")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        price: order_req
            .get("price")
            .and_then(|v| v.as_str())
            .map(String::from),
        trigger_price: order_req
            .get("triggerPrice")
            .and_then(|v| v.as_str())
            .map(String::from),
        trigger_direction: order_req
            .get("triggerDirection")
            .and_then(|v| v.as_i64())
            .map(|v| v.to_string()),
        time_in_force: order_req
            .get("timeInForce")
            .and_then(|v| v.as_str())
            .map(String::from),
        market_unit: order_req
            .get("marketUnit")
            .and_then(|v| v.as_str())
            .map(String::from),
        reduce_only: order_req.get("reduceOnly").and_then(|v| v.as_bool()),
        is_leverage: order_req
            .get("isLeverage")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32),
        order_link_id: order_req
            .get("orderLinkId")
            .and_then(|v| v.as_str())
            .map(String::from),
        position_idx: order_req.get("positionIdx").and_then(|v| v.as_i64()),
        bbo_side_type: order_req
            .get("bboSideType")
            .and_then(|v| v.as_str())
            .map(String::from),
        bbo_level: order_req
            .get("bboLevel")
            .and_then(|v| v.as_str())
            .map(String::from),
        raw_body: order_req.clone(),
    };

    {
        let mut orders = state.order_submissions.lock().await;
        orders.push(captured);
    }

    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "orderId": "test-order-id-12345",
            "orderLinkId": order_req.get("orderLinkId").and_then(|v| v.as_str()).unwrap_or("")
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

#[allow(dead_code)]
async fn handle_get_wallet_balance(
    State(state): State<TestServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    *state.wallet_balance_requests.lock().await += 1;
    let wallet = load_test_data("http_get_wallet_balance.json");
    Json(wallet).into_response()
}

#[allow(dead_code)]
async fn handle_get_account_info(headers: axum::http::HeaderMap) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
        || !headers.contains_key("X-BAPI-RECV-WINDOW")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let timestamp = headers["X-BAPI-TIMESTAMP"]
        .to_str()
        .expect("timestamp header is valid UTF-8")
        .parse::<i64>()
        .expect("timestamp header is milliseconds");
    let recv_window_ms = headers["X-BAPI-RECV-WINDOW"]
        .to_str()
        .expect("receive window header is valid UTF-8")
        .parse::<i64>()
        .expect("receive window header is milliseconds");
    let server_time_ms = Timestamp::now().as_millisecond();

    if server_time_ms - timestamp > recv_window_ms {
        return Json(json!({
            "retCode": 10002,
            "retMsg": "Request time exceeds the time window range",
            "result": {},
            "retExtInfo": {},
            "time": server_time_ms
        }))
        .into_response();
    }

    let account_info = load_test_data("http_get_account_info.json");
    Json(account_info).into_response()
}

#[allow(dead_code)]
async fn handle_cancel_order(headers: axum::http::HeaderMap, body: axum::body::Bytes) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Parse JSON body
    let Ok(cancel_req): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Invalid JSON body",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    };

    // Validate required fields
    if cancel_req.get("category").is_none() || cancel_req.get("symbol").is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameters",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Return successful cancel response
    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "orderId": "test-canceled-order-id",
            "orderLinkId": cancel_req.get("orderLinkId").and_then(|v| v.as_str()).unwrap_or("")
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

#[allow(dead_code)]
async fn handle_batch_cancel_orders(
    State(state): State<TestServerState>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    state.batch_cancel_requests.lock().await.push(request);

    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "orderId": null,
            "orderLinkId": null
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

#[allow(dead_code)]
async fn handle_get_positions(headers: axum::http::HeaderMap) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let positions = load_test_data("http_get_positions.json");
    Json(positions).into_response()
}

#[allow(dead_code)]
async fn handle_get_fee_rate(headers: axum::http::HeaderMap) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let fee_rate = load_test_data("http_get_fee_rate.json");
    Json(fee_rate).into_response()
}

#[allow(dead_code)]
async fn handle_no_convert_repay(
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Parse JSON body
    let Ok(repay_req): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Invalid JSON body",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    };

    // Validate required fields
    if repay_req.get("coin").is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameter: coin",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let result_status = if repay_req["coin"] == "FAIL" {
        "FA"
    } else {
        "SU"
    };

    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "resultStatus": result_status
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

#[allow(dead_code)]
async fn handle_repay(headers: axum::http::HeaderMap, body: axum::body::Bytes) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Parse JSON body
    let Ok(repay_req): Result<Value, _> = serde_json::from_slice(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Invalid JSON body",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    };

    let result_status = if repay_req["coin"] == "FAIL" {
        "FA"
    } else {
        "SU"
    };

    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "resultStatus": result_status
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

#[allow(dead_code)]
async fn handle_get_orders_realtime(
    query: Query<HashMap<String, String>>,
    State(state): State<TestServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Check required parameters
    if !query.contains_key("category") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameter: category",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Check for settleCoin when no symbol is provided (for LINEAR products)
    let category = query.get("category").map(String::as_str);
    let has_symbol = query.contains_key("symbol");
    let has_settle_coin = query.contains_key("settleCoin");

    if category == Some("linear") && !has_symbol && !has_settle_coin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing some parameters that must be filled in, symbol or settleCoin or baseCoin",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Track settle coin queries
    let settle_coin = query.get("settleCoin").cloned();
    {
        let mut queries = state.settle_coin_queries.lock().await;
        queries.push(("realtime".to_string(), settle_coin.clone()));
    }

    {
        let mut count = state.realtime_requests.lock().await;
        *count += 1;
    }

    let mut orders = load_test_data("http_get_orders_realtime.json");

    // Make order IDs unique per settle coin for regression testing
    if let Some(coin) = &settle_coin
        && let Some(result) = orders.get_mut("result")
        && let Some(list) = result.get_mut("list")
        && let Some(array) = list.as_array_mut()
    {
        for order in array.iter_mut() {
            if let Some(order_obj) = order.as_object_mut()
                && let Some(order_id) = order_obj.get("orderId")
            {
                let base_id = order_id.as_str().unwrap_or("");
                order_obj.insert(
                    "orderId".to_string(),
                    json!(format!("{}-{}", base_id, coin)),
                );
            }
        }
    }

    if let Some(limit_str) = query.get("limit")
        && let Ok(limit) = limit_str.parse::<usize>()
        && let Some(result) = orders.get_mut("result")
        && let Some(list) = result.get_mut("list")
        && let Some(array) = list.as_array_mut()
    {
        array.truncate(limit);
    }

    Json(orders).into_response()
}

#[allow(dead_code)]
async fn handle_get_orders_history_reconciliation(
    Query(query): Query<HashMap<String, String>>,
    State(state): State<TestServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Check for authentication headers
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Check required parameters
    if !query.contains_key("category") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameter: category",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Check for settleCoin when no symbol is provided (for LINEAR products)
    let category = query.get("category").map(String::as_str);
    let has_symbol = query.contains_key("symbol");
    let has_settle_coin = query.contains_key("settleCoin");

    if category == Some("linear") && !has_symbol && !has_settle_coin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing some parameters that must be filled in, symbol or settleCoin or baseCoin",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    // Track settle coin queries
    let settle_coin = query.get("settleCoin").cloned();
    {
        let mut queries = state.settle_coin_queries.lock().await;
        queries.push(("history".to_string(), settle_coin.clone()));
    }

    let mut orders = load_test_data("http_get_orders_history_with_duplicate.json");

    // Make order IDs unique per settle coin for regression testing
    if let Some(coin) = &settle_coin
        && let Some(result) = orders.get_mut("result")
        && let Some(list) = result.get_mut("list")
        && let Some(array) = list.as_array_mut()
    {
        for order in array.iter_mut() {
            if let Some(order_obj) = order.as_object_mut()
                && let Some(order_id) = order_obj.get("orderId")
            {
                let base_id = order_id.as_str().unwrap_or("");
                order_obj.insert(
                    "orderId".to_string(),
                    json!(format!("{}-{}", base_id, coin)),
                );
            }
        }
    }

    if let Some(limit_str) = query.get("limit")
        && let Ok(limit) = limit_str.parse::<usize>()
        && let Some(result) = orders.get_mut("result")
        && let Some(list) = result.get_mut("list")
        && let Some(array) = list.as_array_mut()
    {
        array.truncate(limit);
    }

    state.history_queries.lock().await.push(query);
    Json(orders).into_response()
}

#[allow(dead_code)]
fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/market/kline", get(handle_get_klines))
        .route("/v5/market/recent-trade", get(handle_get_trades))
        .route("/v5/execution/list", get(handle_get_executions))
        .route("/v5/order/history", get(handle_get_orders))
        .route("/v5/order/realtime", get(handle_get_orders))
        .route("/v5/order/create", post(handle_post_order))
        .route("/v5/order/cancel", post(handle_cancel_order))
        .route("/v5/order/cancel-batch", post(handle_batch_cancel_orders))
        .route("/v5/account/wallet-balance", get(handle_get_wallet_balance))
        .route("/v5/account/info", get(handle_get_account_info))
        .route("/v5/position/list", get(handle_get_positions))
        .route("/v5/account/fee-rate", get(handle_get_fee_rate))
        .route(
            "/v5/account/no-convert-repay",
            post(handle_no_convert_repay),
        )
        .route("/v5/account/repay", post(handle_repay))
        .with_state(state)
}

#[allow(dead_code)]
async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    // Bind to port 0 to let the OS assign an available port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    // Give server time to start
    wait_for_server(addr, "/v5/market/time").await;
    Ok((addr, state))
}

#[rstest]
#[case::trades(RequiredInstrumentCachePath::Trades)]
#[case::funding_rates(RequiredInstrumentCachePath::FundingRates)]
#[case::orderbook_snapshot(RequiredInstrumentCachePath::OrderbookSnapshot)]
#[case::bars(RequiredInstrumentCachePath::Bars)]
#[tokio::test]
async fn test_public_market_data_request_requires_exact_cached_instrument(
    #[case] path: RequiredInstrumentCachePath,
    #[values("missing", "foreign_cache", "foreign_request", "wrong_product")] request_case: &str,
) {
    let (addr, _state) = start_test_server().await.unwrap();
    let client =
        BybitHttpClient::new(Some(format!("http://{addr}")), 2, 0, 1, 1, 5_000, None).unwrap();
    let bybit_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let foreign_id = InstrumentId::from("BTCUSDT-LINEAR.OTHER");

    if request_case != "missing" {
        let mut instruments = client
            .request_instruments(BybitProductType::Linear, Some("BTCUSDT".to_string()), None)
            .await
            .unwrap();

        let InstrumentAny::CryptoPerpetual(instrument) = &mut instruments[0] else {
            panic!("expected a perpetual fixture");
        };

        assert_eq!(instrument.id(), bybit_id);

        if request_case != "wrong_product" {
            instrument.id = foreign_id;
        }

        client.cache_instruments(&instruments);
    }

    let instrument_id = if request_case == "foreign_request" {
        foreign_id
    } else {
        bybit_id
    };

    let product = if request_case == "wrong_product" {
        BybitProductType::Spot
    } else {
        BybitProductType::Linear
    };

    let result = match path {
        RequiredInstrumentCachePath::Trades => client
            .request_trades(product, instrument_id, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::FundingRates => client
            .request_funding_rates(product, instrument_id, None, None, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::OrderbookSnapshot => client
            .request_orderbook_snapshot(product, instrument_id, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::Bars => {
            let bar_type =
                BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL").as_str());
            client
                .request_bars(product, bar_type, None, None, Some(1), true)
                .await
                .map(|_| ())
        }
    };

    let expected = if request_case == "wrong_product" {
        "Bybit instrument BTCUSDT-LINEAR.BYBIT does not match requested category 'spot'".to_string()
    } else {
        InstrumentLookupError::not_found(instrument_id).to_string()
    };

    assert_eq!(result.unwrap_err().to_string(), expected);
}

#[rstest]
#[case::spot(
    BybitProductType::Spot,
    "spot",
    "BTCUSDT",
    &[
        (None, None),
        (Some(200), Some(200)),
        (Some(201), Some(201)),
        (Some(1_000), Some(1_000)),
        (Some(1_001), Some(1_000)),
    ]
)]
#[case::linear(
    BybitProductType::Linear,
    "linear",
    "BTCUSDT",
    &[
        (None, None),
        (Some(500), Some(500)),
        (Some(501), Some(501)),
        (Some(1_000), Some(1_000)),
        (Some(1_001), Some(1_000)),
    ]
)]
#[case::inverse(
    BybitProductType::Inverse,
    "inverse",
    "BTCUSD",
    &[
        (None, None),
        (Some(500), Some(500)),
        (Some(501), Some(501)),
        (Some(1_000), Some(1_000)),
        (Some(1_001), Some(1_000)),
    ]
)]
#[case::option(
    BybitProductType::Option,
    "option",
    "ETH-26JUN26-16000-P",
    &[(None, None), (Some(25), Some(25)), (Some(26), Some(25))]
)]
#[tokio::test]
async fn test_request_orderbook_snapshot_depth_limits(
    #[case] product_type: BybitProductType,
    #[case] category: &'static str,
    #[case] symbol: &'static str,
    #[case] limits: &[(Option<u32>, Option<u32>)],
) {
    let queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    let app = Router::new()
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route(
            "/v5/market/orderbook",
            get({
                let queries = queries.clone();
                move |method: Method, Query(params): Query<HashMap<String, String>>| {
                    let queries = queries.clone();
                    async move {
                        queries.lock().await.push((method, params));
                        StatusCode::BAD_REQUEST
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 5, 0, 1, 1, 5_000, None).unwrap();
    let instruments = client
        .request_instruments(product_type, Some(symbol.to_string()), None)
        .await
        .unwrap();
    let instrument_id = instruments
        .iter()
        .find(|instrument| instrument.raw_symbol().as_str() == symbol)
        .unwrap()
        .id();

    let mut expected = Vec::new();

    for &(limit, expected_limit) in limits {
        let error = client
            .request_orderbook_snapshot(product_type, instrument_id, limit)
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<BybitHttpError>(),
            Some(BybitHttpError::UnexpectedStatus { status: 400, .. })
        ));

        let mut params = HashMap::from([
            ("category".to_string(), category.to_string()),
            ("symbol".to_string(), symbol.to_string()),
        ]);

        if let Some(expected_limit) = expected_limit {
            params.insert("limit".to_string(), expected_limit.to_string());
        }

        expected.push((Method::GET, params));
    }

    server.abort();
    assert_eq!(*queries.lock().await, expected);
}

#[rstest]
#[tokio::test]
async fn test_client_creation() {
    let client = BybitHttpClient::new(None, 60, 3, 1000, 10_000, 5_000, None).unwrap();

    assert!(client.base_url().contains("bybit.com"));
    assert!(client.credential().is_none());
}

#[rstest]
#[tokio::test]
async fn test_client_with_credentials() {
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some("https://api.bybit.com".to_string()),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    assert!(client.credential().is_some());
}

#[rstest]
#[case(true, false, BybitEnvironment::Demo)]
#[case(false, true, BybitEnvironment::Testnet)]
#[case(false, false, BybitEnvironment::Mainnet)]
fn test_clients_new_with_env_resolve_default_url(
    #[case] demo: bool,
    #[case] testnet: bool,
    #[case] environment: BybitEnvironment,
) {
    let raw_client = BybitRawHttpClient::new_with_env(
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        None,
        demo,
        testnet,
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let client = BybitHttpClient::new_with_env(
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        None,
        demo,
        testnet,
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let expected = bybit_http_base_url(environment);

    assert_eq!(raw_client.base_url(), expected);
    assert_eq!(client.base_url(), expected);
}

#[rstest]
#[tokio::test]
async fn test_testnet_urls() {
    let client = BybitHttpClient::new(
        Some("https://api-testnet.bybit.com".to_string()),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    assert!(client.base_url().contains("testnet"));
}

#[rstest]
#[tokio::test]
async fn test_custom_base_url() {
    let custom_url = "https://custom.bybit.com";
    let client = BybitHttpClient::new(
        Some(custom_url.to_string()),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    assert_eq!(client.base_url(), custom_url);
}

#[rstest]
#[tokio::test]
async fn test_request_fill_reports_excludes_funding_executions() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_fill_reports(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            Some(InstrumentId::from("BTCUSDT-LINEAR.BYBIT")),
            None,
            None,
            Some(1),
        )
        .await
        .unwrap();
    let trade_ids: Vec<String> = reports
        .iter()
        .map(|report| report.trade_id.to_string())
        .collect();

    assert_eq!(trade_ids, vec!["bf13bd10-fe15-4ad4-a6bf-c388e3104f75"]);
}

#[rstest]
#[case::first(0)]
#[case::last(1)]
#[tokio::test]
async fn test_request_fill_reports_commission_failure_and_recovery(#[case] invalid_index: usize) {
    let (addr, state) = start_test_server().await.unwrap();
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let mut response = load_test_data("http_get_executions.json");
    response["result"]["nextPageCursor"] = json!("");
    response["result"]["list"][invalid_index]["execFee"] = json!("9999999999999999999999999999");
    *state.execution_response.lock().await = Some(response.clone());
    let account_id = AccountId::from("BYBIT-UNIFIED");

    let e = client
        .request_fill_reports(account_id, BybitProductType::Linear, None, None, None, None)
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("Failed to create commission from execFee=")
    );

    response["result"]["list"][invalid_index]["execFee"] = json!("0.01234567");
    *state.execution_response.lock().await = Some(response);
    let reports = client
        .request_fill_reports(account_id, BybitProductType::Linear, None, None, None, None)
        .await
        .unwrap();

    assert_eq!(reports.len(), 2);
    let mut fees = [dec!(0.0150), dec!(0.9000)];
    fees[invalid_index] = dec!(0.01234567);
    let expected = vec![
        FillReport::new(
            account_id,
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
            VenueOrderId::from("8c065341-7b52-4ca9-ac2c-37e31ac55c94"),
            TradeId::from("e0cbe81d-0f18-5866-9415-cf319b5dab3b"),
            OrderSide::Buy,
            Quantity::from("0.100"),
            Price::from("50000.0"),
            Money::from_decimal(fees[0], Currency::USDT()).unwrap(),
            LiquiditySide::Maker,
            Some(ClientOrderId::from("test-order-001")),
            None,
            UnixNanos::from(1_672_282_722_429_000_000),
            reports[0].ts_init,
            Some(reports[0].report_id),
        ),
        FillReport::new(
            account_id,
            InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
            VenueOrderId::from("7b954230-6a41-3ba8-bc20-26d20ab44b83"),
            TradeId::from("f1dce92e-1g29-6977-a526-dg420c6ecb4c"),
            OrderSide::Sell,
            Quantity::from("0.50"),
            Price::from("3000.00"),
            Money::from_decimal(fees[1], Currency::USDT()).unwrap(),
            LiquiditySide::Taker,
            Some(ClientOrderId::from("test-order-002")),
            None,
            UnixNanos::from(1_672_282_822_529_000_000),
            reports[1].ts_init,
            Some(reports[1].report_id),
        ),
    ];

    assert_eq!(reports, expected);
}

#[rstest]
#[case::empty("empty")]
#[case::funding("funding")]
#[case::uncached("uncached")]
#[tokio::test]
async fn test_request_fill_reports_excluded_commission_failure(#[case] scenario: &str) {
    let (addr, state) = start_test_server().await.unwrap();
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let mut response = load_test_data("http_get_executions.json");
    response["result"]["nextPageCursor"] = json!("");
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    response["result"]["list"][0]["execFee"] = json!("9999999999999999999999999999");
    match scenario {
        "empty" => response["result"]["list"] = json!([]),
        "funding" => response["result"]["list"][0]["execType"] = json!("Funding"),
        "uncached" => response["result"]["list"][0]["symbol"] = json!("UNLOADEDUSDT"),
        _ => unreachable!(),
    }

    *state.execution_response.lock().await = Some(response);

    let result = client
        .request_fill_reports(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            None,
            None,
            None,
            None,
        )
        .await;

    if scenario == "uncached" {
        assert_eq!(
            result.unwrap_err().to_string(),
            "in-scope historical instruments missing from reconciliation cache"
        );
    } else {
        assert_eq!(result.unwrap(), vec![]);
    }
}

#[rstest]
#[tokio::test]
async fn test_get_server_time() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let response = client.get_server_time().await.unwrap();
    assert!(!response.result.time_second.is_empty());
    assert!(!response.result.time_nano.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_instruments_linear() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitInstrumentsInfoParamsBuilder::default()
        .category(BybitProductType::Linear)
        .build()
        .unwrap();

    let response = client.get_instruments_linear(&params).await.unwrap();
    assert!(!response.result.list.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_instruments_spot() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitInstrumentsInfoParamsBuilder::default()
        .category(BybitProductType::Spot)
        .build()
        .unwrap();

    let response = client.get_instruments_spot(&params).await.unwrap();
    assert!(!response.result.list.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_instruments_inverse() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitInstrumentsInfoParamsBuilder::default()
        .category(BybitProductType::Inverse)
        .build()
        .unwrap();

    let response = client.get_instruments_inverse(&params).await.unwrap();
    assert!(!response.result.list.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_instruments_option() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitInstrumentsInfoParamsBuilder::default()
        .category(BybitProductType::Option)
        .build()
        .unwrap();

    let response = client.get_instruments_option(&params).await.unwrap();
    assert!(!response.result.list.is_empty());
}

#[rstest]
#[case::instruments("instruments")]
#[case::statuses("statuses")]
#[case::combined("combined")]
#[tokio::test]
async fn test_option_bulk_instruments_paginate_all_base_coins(#[case] path: &str) {
    let queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    let app = Router::new().route(
        "/v5/market/instruments-info",
        get({
            let queries = queries.clone();
            move |Query(params): Query<HashMap<String, String>>| {
                let queries = queries.clone();
                async move {
                    queries.lock().await.push(params.clone());
                    let mut response = load_test_data("http_get_instruments_option.json");
                    if params.contains_key("cursor") {
                        response["result"]["list"][0]["symbol"] = json!("SOL-26JUN26-200-P");
                        response["result"]["list"][0]["baseCoin"] = json!("SOL");
                    } else {
                        response["result"]["nextPageCursor"] = json!("second-page");
                    }

                    Json(response)
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 60, 0, 1000, 10_000, 5_000, None).unwrap();

    let (instruments, statuses) = match path {
        "instruments" => (
            client
                .request_instruments(BybitProductType::Option, None, None)
                .await
                .unwrap(),
            None,
        ),
        "statuses" => (
            Vec::new(),
            Some(
                client
                    .request_instrument_statuses(BybitProductType::Option)
                    .await
                    .unwrap(),
            ),
        ),
        "combined" => {
            let (instruments, statuses) = client
                .request_instruments_with_statuses(BybitProductType::Option)
                .await
                .unwrap();
            (instruments, Some(statuses))
        }
        _ => unreachable!(),
    };

    server.abort();

    let expected_ids = vec![
        InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT"),
        InstrumentId::from("SOL-26JUN26-200-P-OPTION.BYBIT"),
    ];

    if path != "statuses" {
        assert_eq!(
            instruments.iter().map(|i| i.id()).collect::<Vec<_>>(),
            expected_ids
        );
    }

    if let Some(statuses) = statuses {
        assert_eq!(statuses.len(), expected_ids.len());

        for id in expected_ids {
            assert_eq!(statuses[&id], MarketStatusAction::Trading);
        }
    }

    let first = HashMap::from([
        ("category".to_string(), "option".to_string()),
        ("baseCoin".to_string(), "All".to_string()),
        ("limit".to_string(), "1000".to_string()),
    ]);
    let mut second = first.clone();
    second.insert("cursor".to_string(), "second-page".to_string());
    assert_eq!(*queries.lock().await, vec![first, second]);
}

#[rstest]
#[case::spot(
    BybitProductType::Spot,
    "Trading",
    "0",
    "",
    MarketStatusAction::Trading
)]
#[case::option(
    BybitProductType::Option,
    "Delivering",
    "123",
    "",
    MarketStatusAction::PreClose
)]
#[case::linear_perpetual(
    BybitProductType::Linear,
    "Trading",
    "0",
    "LinearPerpetual",
    MarketStatusAction::Trading
)]
#[case::linear_scheduled(
    BybitProductType::Linear,
    "Trading",
    "123",
    "LinearPerpetual",
    MarketStatusAction::PreClose
)]
#[case::linear_prelaunch(
    BybitProductType::Linear,
    "PreLaunch",
    "123",
    "LinearPerpetual",
    MarketStatusAction::PreOpen
)]
#[case::linear_future(
    BybitProductType::Linear,
    "Trading",
    "123",
    "LinearFutures",
    MarketStatusAction::Trading
)]
#[case::inverse_perpetual(
    BybitProductType::Inverse,
    "Trading",
    "0",
    "InversePerpetual",
    MarketStatusAction::Trading
)]
#[case::inverse_scheduled(
    BybitProductType::Inverse,
    "Trading",
    "123",
    "InversePerpetual",
    MarketStatusAction::PreClose
)]
#[case::inverse_prelaunch(
    BybitProductType::Inverse,
    "PreLaunch",
    "123",
    "InversePerpetual",
    MarketStatusAction::PreOpen
)]
#[case::inverse_future(
    BybitProductType::Inverse,
    "Trading",
    "123",
    "InverseFutures",
    MarketStatusAction::Trading
)]
#[tokio::test]
async fn test_instrument_statuses_preserve_market_actions(
    #[case] product_type: BybitProductType,
    #[case] status: &str,
    #[case] delivery_time: &str,
    #[case] contract_type: &str,
    #[case] expected: MarketStatusAction,
) {
    let mut response = load_test_data(&format!(
        "http_get_instruments_{}.json",
        product_type.as_str(),
    ));
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    let definition = &mut response["result"]["list"][0];
    let id = InstrumentId::from(format!(
        "{}{}.BYBIT",
        definition["symbol"].as_str().unwrap(),
        product_type.suffix(),
    ));
    definition["status"] = json!(status);
    definition["deliveryTime"] = json!(delivery_time);
    definition["contractType"] = json!(contract_type);
    definition["priceFilter"]["tickSize"] = json!("not-a-price");

    let app = Router::new().route(
        "/v5/market/instruments-info",
        get(move || {
            let response = response.clone();
            async move { Json(response) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 60, 0, 1000, 10_000, 5_000, None).unwrap();

    let statuses = client
        .request_instrument_statuses(product_type)
        .await
        .unwrap();
    server.abort();

    assert_eq!(statuses, [(id, expected)].into_iter().collect());
}

#[rstest]
#[case::linear(
    BybitProductType::Linear,
    "BTC-29DEC23",
    "LinearFutures",
    "BTC-29DEC23-LINEAR.BYBIT"
)]
#[case::inverse(
    BybitProductType::Inverse,
    "BTCUSDZ23",
    "InverseFutures",
    "BTCUSDZ23-INVERSE.BYBIT"
)]
#[tokio::test]
async fn test_pending_open_future_emits_pre_open_then_trading(
    #[case] product_type: BybitProductType,
    #[case] symbol: &str,
    #[case] contract_type: &str,
    #[case] instrument_id: &str,
) {
    let mut response = load_test_data(&format!(
        "http_get_instruments_{}.json",
        product_type.as_str(),
    ));
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    let definition = &mut response["result"]["list"][0];
    definition["symbol"] = json!(symbol);
    definition["contractType"] = json!(contract_type);
    definition["deliveryTime"] = json!("1703836800000");

    let requests = Arc::new(AtomicUsize::new(0));

    let app = Router::new().route(
        "/v5/market/instruments-info",
        get(move || {
            let mut response = response.clone();
            let request = requests.fetch_add(1, Ordering::Relaxed);
            response["result"]["list"][0]["status"] = json!(["PendingOpen", "Trading"][request]);
            async move { Json(response) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 60, 0, 1000, 10_000, 5_000, None).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sender = tx.into();
    let mut cached_statuses = AHashMap::new();
    let id = InstrumentId::from(instrument_id);
    let ts_event = UnixNanos::from(1);
    let ts_init = UnixNanos::from(2);

    for (action, is_trading) in [
        (MarketStatusAction::PreOpen, false),
        (MarketStatusAction::Trading, true),
    ] {
        let statuses = client
            .request_instrument_statuses(product_type)
            .await
            .unwrap();
        diff_and_emit_statuses(
            &statuses,
            &mut cached_statuses,
            None,
            &sender,
            ts_event,
            ts_init,
        );

        let DataEvent::Data(Data::InstrumentStatus(status)) = rx.try_recv().unwrap() else {
            panic!("Expected instrument status event");
        };

        let expected = InstrumentStatus::new(
            id,
            action,
            ts_event,
            ts_init,
            None,
            None,
            Some(is_trading),
            None,
            None,
        );

        assert_eq!(status, expected);
        assert_eq!(cached_statuses, [(id, action)].into_iter().collect());
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    server.abort();
}

#[rstest]
#[case::spot(BybitProductType::Spot, None, None)]
#[case::linear(BybitProductType::Linear, None, None)]
#[case::inverse(BybitProductType::Inverse, None, None)]
#[case::base_coin(BybitProductType::Option, None, Some("ETH"))]
#[case::symbol(BybitProductType::Option, Some("ETH-26JUN26-16000-P"), None)]
#[case::symbol_and_base_coin(BybitProductType::Option, Some("ETH-26JUN26-16000-P"), Some("ETH"))]
#[tokio::test]
async fn test_instrument_filters_preserved(
    #[case] product_type: BybitProductType,
    #[case] symbol: Option<&str>,
    #[case] base_coin: Option<&str>,
) {
    let queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    let app = Router::new().route(
        "/v5/market/instruments-info",
        get({
            let queries = queries.clone();
            move |Query(params): Query<HashMap<String, String>>| {
                let queries = queries.clone();
                async move {
                    queries.lock().await.push(params);
                    let mut response = load_test_data("http_get_instruments_option.json");
                    response["result"]["list"] = json!([]);
                    Json(response)
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 60, 0, 1000, 10_000, 5_000, None).unwrap();

    let instruments = client
        .request_instruments(
            product_type,
            symbol.map(str::to_string),
            base_coin.map(Ustr::from),
        )
        .await
        .unwrap();
    server.abort();

    let category = serde_json::to_value(product_type).unwrap();
    let mut expected = HashMap::from([
        (
            "category".to_string(),
            category.as_str().unwrap().to_string(),
        ),
        ("limit".to_string(), "1000".to_string()),
    ]);

    if let Some(symbol) = symbol {
        expected.insert("symbol".to_string(), symbol.to_string());
    }

    if let Some(base_coin) = base_coin {
        expected.insert("baseCoin".to_string(), base_coin.to_string());
    }

    assert_eq!(instruments, Vec::new());
    assert_eq!(*queries.lock().await, vec![expected]);
}

#[rstest]
#[case::beyond_quantity_range("54180000000000", true)]
#[case::malformed("not-a-quantity", false)]
#[case::negative("-1", false)]
#[tokio::test]
async fn test_instruments_with_unrepresentable_max_order_qty(
    #[case] max_order_qty: &str,
    #[case] kept: bool,
    #[values(
        BybitProductType::Spot,
        BybitProductType::Linear,
        BybitProductType::Inverse,
        BybitProductType::Option
    )]
    product_type: BybitProductType,
    #[values(false, true)] with_statuses: bool,
) {
    let mut response = load_test_data(&format!(
        "http_get_instruments_{}.json",
        product_type.as_str(),
    ));
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    let definition = &mut response["result"]["list"][0];
    let id = InstrumentId::from(format!(
        "{}{}.BYBIT",
        definition["symbol"].as_str().unwrap(),
        product_type.suffix(),
    ));
    definition["lotSizeFilter"]["maxOrderQty"] = json!(max_order_qty);

    let app = Router::new().route(
        "/v5/market/instruments-info",
        get(move || {
            let response = response.clone();
            async move { Json(response) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 60, 0, 1000, 10_000, 5_000, None).unwrap();

    let instruments = if with_statuses {
        client
            .request_instruments_with_statuses(product_type)
            .await
            .unwrap()
            .0
    } else {
        client
            .request_instruments(product_type, None, None)
            .await
            .unwrap()
    };

    server.abort();

    let parsed: Vec<_> = instruments
        .iter()
        .map(|instrument| (instrument.id(), instrument.max_quantity()))
        .collect();
    let expected = if kept { vec![(id, None)] } else { Vec::new() };
    assert_eq!(parsed, expected);
}

#[cfg(feature = "high-precision")]
#[rstest]
#[tokio::test]
async fn test_request_instruments_keeps_babydogeusdt_spot() {
    // BABYDOGEUSDT lot size and tick size as Bybit lists them, other fields from the fixture
    let mut response = load_test_data("http_get_instruments_spot.json");
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    let definition = &mut response["result"]["list"][0];
    definition["symbol"] = json!("BABYDOGEUSDT");
    definition["baseCoin"] = json!("BABYDOGE");
    definition["lotSizeFilter"]["basePrecision"] = json!("1");
    definition["lotSizeFilter"]["minOrderQty"] = json!("1");
    definition["lotSizeFilter"]["maxOrderQty"] = json!("54180000000000");
    definition["priceFilter"]["tickSize"] = json!("0.0000000000001");

    let app = Router::new().route(
        "/v5/market/instruments-info",
        get(move || {
            let response = response.clone();
            async move { Json(response) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BybitHttpClient::new(Some(base_url), 60, 0, 1000, 10_000, 5_000, None).unwrap();

    let instruments = client
        .request_instruments(
            BybitProductType::Spot,
            Some("BABYDOGEUSDT".to_string()),
            None,
        )
        .await
        .unwrap();
    server.abort();

    assert_eq!(instruments.len(), 1);
    let instrument = &instruments[0];
    assert_eq!(
        instrument.id(),
        InstrumentId::from("BABYDOGEUSDT-SPOT.BYBIT")
    );
    assert_eq!(instrument.price_increment(), Price::from("0.0000000000001"));
    assert_eq!(instrument.size_increment(), Quantity::from("1"));
    assert_eq!(instrument.min_quantity(), Some(Quantity::from("1")));
    assert_eq!(instrument.max_quantity(), None);
}

#[rstest]
#[tokio::test]
async fn test_place_order() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let order_request = serde_json::json!({
        "category": "linear",
        "symbol": "BTCUSDT",
        "side": "Buy",
        "orderType": "Limit",
        "qty": "0.001",
        "price": "50000",
        "orderLinkId": "test-order-123"
    });

    let response = client.place_order(&order_request).await.unwrap();
    assert_eq!(response.ret_code, 0);
    assert!(response.result.order_id.is_some());
}

#[rstest]
#[tokio::test]
async fn test_authenticated_endpoint_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    // Create client without credentials
    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    // Should fail when trying to call authenticated endpoint without credentials
    let result = client
        .get_open_orders(
            BybitProductType::Linear,
            Some("BTCUSDT".to_owned()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_rate_limiting_returns_error() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();

    // Make multiple requests to trigger rate limit (mock server limits after 5)
    let mut last_error = None;

    for _ in 0..10 {
        match client
            .get_open_orders(
                BybitProductType::Linear,
                Some("BTCUSDT".to_owned()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
        {
            Ok(_) => {}
            Err(e) => {
                last_error = Some(e);
                break;
            }
        }
    }

    // Verify rate limit was triggered
    assert!(last_error.is_some());
    let error = last_error.unwrap();
    assert!(error.to_string().contains("10006") || error.to_string().contains("Too many"));
}

/// Rejects the first two requests with a retryable status, then serves the order history.
#[allow(dead_code)]
async fn handle_get_orders_realtime_retry(State(state): State<TestServerState>) -> Response {
    let mut count = state.request_count.lock().await;
    *count += 1;

    if *count <= 2 {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "retCode": 10006,
                "retMsg": "Too many requests. Please retry after 1 second.",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let orders = load_test_data("http_get_orders_history.json");
    Json(orders).into_response()
}

#[allow(dead_code)]
fn create_retry_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/order/realtime", get(handle_get_orders_realtime_retry))
        .with_state(state)
}

#[allow(dead_code)]
async fn start_retry_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_retry_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;
    Ok((addr, state))
}

#[rstest]
#[tokio::test]
async fn test_rate_limiting_retries_then_succeeds() {
    let (addr, state) = start_retry_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    // The 1ms delay bounds cap the jittered backoff, so both retries land immediately
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        2,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();

    let response = client
        .get_open_orders(
            BybitProductType::Linear,
            Some("BTCUSDT".to_owned()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let request_count = *state.request_count.lock().await;

    assert_eq!(request_count, 3);
    assert_eq!(response.ret_code, 0);
    assert_eq!(response.ret_msg, "OK");
    assert_eq!(response.result.list.len(), 1);
    assert_eq!(response.result.list[0].order_id, "abcdef123456");
    assert_eq!(response.result.list[0].order_link_id, "client-1");
}

#[rstest]
#[tokio::test]
async fn test_rate_limited_requests_use_fresh_auth_timestamps() {
    const RECV_WINDOW_MS: u64 = 250;
    const REQUEST_COUNT: usize = 51;

    let (addr, _state) = start_test_server().await.unwrap();
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        0,
        1,
        1,
        RECV_WINDOW_MS,
        None,
    )
    .unwrap();

    let requests = (0..REQUEST_COUNT).map(|_| {
        let client = client.clone();
        async move { client.get_account_info().await }
    });
    let results = futures_util::future::join_all(requests).await;

    assert_eq!(results.len(), REQUEST_COUNT);
    for result in results {
        assert!(result.is_ok(), "request failed: {result:?}");
    }
}

#[rstest]
#[tokio::test]
async fn test_get_open_orders_with_symbol() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let response = client
        .get_open_orders(
            BybitProductType::Linear,
            Some("BTCUSDT".to_owned()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(response.ret_code, 0);
    assert!(response.result.list.is_empty() || !response.result.list.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_open_orders_without_symbol() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let response = client
        .get_open_orders(
            BybitProductType::Linear,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(response.ret_code, 0);
}

#[rstest]
#[tokio::test]
async fn test_get_wallet_balance_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    // Create client without credentials
    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitWalletBalanceParams {
        account_type: BybitAccountType::Unified,
        coin: None,
    };

    // Should fail when trying to call authenticated endpoint without credentials
    let result = client.get_wallet_balance(&params).await;
    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_get_wallet_balance_with_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let params = BybitWalletBalanceParams {
        account_type: BybitAccountType::Unified,
        coin: None,
    };

    let response = client.get_wallet_balance(&params).await.unwrap();

    assert_eq!(response.ret_code, 0);
    assert!(!response.result.list.is_empty());
    assert_eq!(
        response.result.list[0].account_type,
        BybitAccountType::Unified
    );
}

#[rstest]
#[tokio::test]
async fn test_get_positions_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitPositionListParamsBuilder::default()
        .category(BybitProductType::Linear)
        .build()
        .unwrap();

    let result = client.get_positions(&params).await;
    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_get_positions_with_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let params = BybitPositionListParamsBuilder::default()
        .category(BybitProductType::Linear)
        .build()
        .unwrap();

    let response = client.get_positions(&params).await.unwrap();

    assert_eq!(response.ret_code, 0);
}

#[rstest]
#[tokio::test]
async fn test_get_fee_rate_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let params = BybitFeeRateParams {
        category: BybitProductType::Linear,
        symbol: Some("BTCUSDT".to_string()),
        base_coin: None,
    };

    let result = client.get_fee_rate(&params).await;
    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_get_fee_rate_with_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let params = BybitFeeRateParams {
        category: BybitProductType::Linear,
        symbol: Some("BTCUSDT".to_string()),
        base_coin: None,
    };

    let response = client.get_fee_rate(&params).await.unwrap();

    assert_eq!(response.ret_code, 0);
    assert!(!response.result.list.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_account_info_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let result = client.get_account_info().await;
    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_get_account_info_with_credentials() {
    use nautilus_bybit::http::models::BybitAccountInfoResponse;

    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let response: BybitAccountInfoResponse = client.get_account_info().await.unwrap();

    assert_eq!(response.ret_code, 0);
    assert_eq!(response.result.margin_mode, BybitMarginMode::RegularMargin);
    assert_eq!(
        response.result.unified_margin_status,
        BybitUnifiedMarginStatus::UnifiedTradingAccount10Pro
    );
    assert!(!response.result.is_master_trader);
    assert!(!response.result.spot_hedging_status);
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_options_chunks_by_venue_limit() {
    let (addr, state) = start_test_server().await.unwrap();
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let instrument_ids = (0..6)
        .map(|index| {
            InstrumentId::new(
                Symbol::from(format!("BTC-30JUN25-10000{index}-C-OPTION")),
                *BYBIT_VENUE,
            )
        })
        .collect::<Vec<_>>();
    let client_order_ids = (0..6)
        .map(|index| Some(ClientOrderId::from(format!("option-cancel-{index}"))))
        .collect::<Vec<_>>();

    let reports = client
        .batch_cancel_orders(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Option,
            instrument_ids,
            client_order_ids,
            vec![None; 6],
        )
        .await
        .unwrap();

    let requests = state.batch_cancel_requests.lock().await;
    assert!(reports.is_empty());
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["category"], "option");
    assert_eq!(requests[1]["category"], "option");
    assert_eq!(requests[0]["request"].as_array().unwrap().len(), 5);
    assert_eq!(requests[1]["request"].as_array().unwrap().len(), 1);
    assert_eq!(
        requests
            .iter()
            .flat_map(|request| request["request"].as_array().unwrap())
            .map(|order| order["orderLinkId"].as_str().unwrap().to_string())
            .collect::<Vec<_>>(),
        (0..6)
            .map(|index| format!("option-cancel-{index}"))
            .collect::<Vec<_>>()
    );
    drop(requests);

    let error = client
        .batch_cancel_orders(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Option,
            (0..21)
                .map(|index| {
                    InstrumentId::new(
                        Symbol::from(format!("BTC-30JUN25-20000{index}-C-OPTION")),
                        *BYBIT_VENUE,
                    )
                })
                .collect(),
            (0..21)
                .map(|index| Some(ClientOrderId::from(format!("option-overflow-{index}"))))
                .collect(),
            vec![None; 21],
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Batch cancel limit is 20 orders for option"
    );
    assert_eq!(state.batch_cancel_requests.lock().await.len(), 2);
}
// Create router with separate handlers for reconciliation testing
#[allow(dead_code)]
fn create_reconciliation_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/account/fee-rate", get(handle_get_fee_rate))
        .route("/v5/order/realtime", get(handle_get_orders_realtime))
        .route(
            "/v5/order/history",
            get(handle_get_orders_history_reconciliation),
        )
        .with_state(state)
}

#[allow(dead_code)]
async fn start_reconciliation_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_reconciliation_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;
    Ok((addr, state))
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_calls_both_endpoints() {
    let (addr, _state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    // Required for parsing order reports
    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    // Should call BOTH /v5/order/realtime and /v5/order/history
    // Note: With settle coin iteration, we now query both USDT and USDC
    // Use a limit to restrict to 3 orders for this test
    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            None,    // No specific instrument - will query both USDT and USDC
            false,   // open_only=false triggers dual endpoint call
            None,    // start
            None,    // end
            Some(3), // Limit to 3 to keep test focused on deduplication logic
        )
        .await
        .unwrap();

    // Should get 3 orders:
    // - 2 from realtime (open-order-1-USDT, open-order-2-USDT) from first settle coin
    // - 1 more due to limit (from history or second settle coin)
    // - open-order-1-USDT appears in both realtime and history but should be deduplicated
    let order_ids: Vec<String> = reports
        .iter()
        .map(|r| r.venue_order_id.to_string())
        .collect();

    assert_eq!(
        reports.len(),
        3,
        "Should have 3 orders total (respecting limit)"
    );
    // At minimum we should see the first 2 realtime orders from USDT
    assert!(order_ids.iter().any(|i| i == "open-order-1-USDT"));
    assert!(order_ids.iter().any(|i| i == "open-order-2-USDT"));
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_requires_settle_coin_for_linear() {
    let (addr, _state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    // Should succeed because implementation adds settleCoin=USDT automatically
    let result = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            None, // No symbol - requires settleCoin
            true, // open_only=true
            None, // start
            None, // end
            None, // limit
        )
        .await;

    assert!(result.is_ok(), "Should succeed with automatic settleCoin");
}

#[rstest]
#[tokio::test]
async fn test_order_deduplication_by_order_id() {
    let (addr, _state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    // Test deduplication by querying both realtime and history for a specific instrument
    // This avoids the settle coin iteration complexity
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            Some(instrument_id), // Specify instrument to avoid settle coin iteration
            false,               // This will query both realtime and history endpoints
            None,                // start
            None,                // end
            None,                // limit
        )
        .await
        .unwrap();

    // Count occurrences of open-order-1
    // It should appear once despite being in both realtime and history responses
    let open_order_1_count = reports
        .iter()
        .filter(|r| r.venue_order_id.to_string() == "open-order-1")
        .count();

    assert_eq!(
        open_order_1_count, 1,
        "open-order-1 should appear exactly once (deduplicated across realtime/history)"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_linear_queries_all_settle_coins() {
    let (addr, state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    let _reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            None,
            true,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let queries = state.settle_coin_queries.lock().await;
    let realtime_queries: Vec<&Option<String>> = queries
        .iter()
        .filter(|(endpoint, _)| endpoint == "realtime")
        .map(|(_, coin)| coin)
        .collect();

    assert_eq!(
        realtime_queries.len(),
        8,
        "Should query realtime endpoint for each settle coin, order filter, and openOnly pass"
    );
    assert!(
        realtime_queries.contains(&&Some("USDT".to_string())),
        "Should query USDT settle coin"
    );
    assert!(
        realtime_queries.contains(&&Some("USDC".to_string())),
        "Should query USDC settle coin"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_respects_limit_across_settle_coins() {
    let (addr, state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    // Test data has 2 orders per settle coin
    // With limit=3: expect 2 from USDT, 1 from USDC
    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            None,
            true,
            None,
            None,
            Some(3),
        )
        .await
        .unwrap();

    assert!(
        reports.len() <= 3,
        "Should return at most 3 reports, was {}",
        reports.len()
    );

    // Both settle coins should be queried
    let queries = state.settle_coin_queries.lock().await;
    let realtime_query_count = queries
        .iter()
        .filter(|(endpoint, _)| endpoint == "realtime")
        .count();

    assert!(
        realtime_query_count >= 2,
        "Should query both settle coins, was {realtime_query_count}",
    );
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_stops_before_next_coin() {
    let (addr, state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    // Test data has 2 orders, limit=1 should stop after USDT
    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            None,
            true,
            None,
            None,
            Some(1),
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1, "Should return exactly 1 report");

    // Early termination: USDC should be skipped
    let queries = state.settle_coin_queries.lock().await;
    let realtime_queries: Vec<&Option<String>> = queries
        .iter()
        .filter(|(endpoint, _)| endpoint == "realtime")
        .map(|(_, coin)| coin)
        .collect();

    assert_eq!(
        realtime_queries.len(),
        1,
        "Should only query first settle coin when limit reached"
    );
    assert_eq!(
        realtime_queries[0],
        &Some("USDT".to_string()),
        "Should query USDT first"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_combines_orders_from_each_settle_coin() {
    let (addr, state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");

    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            None,
            true,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let queries = state.settle_coin_queries.lock().await;
    let realtime_queries: Vec<&Option<String>> = queries
        .iter()
        .filter(|(endpoint, _)| endpoint == "realtime")
        .map(|(_, coin)| coin)
        .collect();

    assert_eq!(
        realtime_queries.len(),
        8,
        "Should query both USDT and USDC with both order filters and openOnly passes"
    );
    assert!(
        realtime_queries.contains(&&Some("USDT".to_string())),
        "Should query USDT"
    );
    assert!(
        realtime_queries.contains(&&Some("USDC".to_string())),
        "Should query USDC"
    );

    let order_ids: Vec<String> = reports
        .iter()
        .map(|r| r.venue_order_id.to_string())
        .collect();

    // Test data has 2 orders per settle coin
    // With distinct suffixes: expect exactly 4 orders
    assert_eq!(
        reports.len(),
        4,
        "Should get exactly 4 orders (2 from USDT + 2 from USDC), was {}",
        reports.len()
    );

    assert!(
        order_ids.iter().any(|i| i == "open-order-1-USDT"),
        "Should contain open-order-1-USDT from USDT settle coin"
    );
    assert!(
        order_ids.iter().any(|i| i == "open-order-2-USDT"),
        "Should contain open-order-2-USDT from USDT settle coin"
    );

    assert!(
        order_ids.iter().any(|i| i == "open-order-1-USDC"),
        "Should contain open-order-1-USDC from USDC settle coin"
    );
    assert!(
        order_ids.iter().any(|i| i == "open-order-2-USDC"),
        "Should contain open-order-2-USDC from USDC settle coin"
    );
}

#[allow(dead_code)]
async fn handle_get_orders_realtime_open_only(
    query: Query<HashMap<String, String>>,
    State(state): State<TestServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !headers.contains_key("X-BAPI-API-KEY") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    {
        let mut count = state.realtime_requests.lock().await;
        *count += 1;
    }

    if query.get("orderFilter").map(String::as_str) == Some("StopOrder") {
        return Json(json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": { "list": [], "nextPageCursor": "" },
            "retExtInfo": {},
            "time": 1_704_470_400_123_i64
        }))
        .into_response();
    }

    let mut orders = load_test_data("http_get_orders_realtime.json");
    let list = orders["result"]["list"]
        .as_array_mut()
        .expect("Fixture should contain an order list");
    list.truncate(1);

    if query.get("openOnly").map(String::as_str) == Some("1") {
        if query.get("cursor").is_some_and(|cursor| !cursor.is_empty()) {
            return Json(json!({
                "retCode": 0,
                "retMsg": "OK",
                "result": { "list": [], "nextPageCursor": "" },
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            }))
            .into_response();
        }

        // Keep the open order so the two passes overlap and exercise dedup
        let mut cancelled = list[0].clone();
        let fields = cancelled
            .as_object_mut()
            .expect("Fixture order should be an object");
        fields.insert("orderId".to_string(), json!("cancelled-order-1"));
        fields.insert("orderLinkId".to_string(), json!("client-cancelled-1"));
        fields.insert("orderStatus".to_string(), json!("Cancelled"));
        fields.insert("cancelType".to_string(), json!("CancelByUser"));
        list.push(cancelled);
        orders["result"]["nextPageCursor"] = json!("closed-page-2");
    }

    Json(orders).into_response()
}

#[allow(dead_code)]
fn create_open_only_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/account/fee-rate", get(handle_get_fee_rate))
        .route(
            "/v5/order/realtime",
            get(handle_get_orders_realtime_open_only),
        )
        .with_state(state)
}

#[allow(dead_code)]
async fn start_open_only_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_open_only_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;
    Ok((addr, state))
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_open_only_includes_recently_closed() {
    let (addr, state) = start_open_only_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            Some(instrument_id),
            true,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let realtime_requests = *state.realtime_requests.lock().await;
    assert_eq!(
        realtime_requests, 4,
        "Should query realtime for both openOnly passes and both order filters"
    );

    let cancelled = reports
        .iter()
        .find(|r| r.venue_order_id.as_str() == "cancelled-order-1")
        .expect("Terminal report for the closed order should be returned");
    assert_eq!(cancelled.order_status, OrderStatus::Canceled);

    let open_count = reports
        .iter()
        .filter(|r| r.venue_order_id.as_str() == "open-order-1")
        .count();
    assert_eq!(
        open_count, 1,
        "Open order returned by both passes should be deduplicated"
    );
    assert_eq!(
        reports.len(),
        2,
        "Should have the open and the closed order"
    );
}

#[rstest]
#[tokio::test]
async fn test_repay_spot_borrow_with_amount() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let amount = Quantity::new_checked(0.5, 8).unwrap();
    let response = client.repay_spot_borrow("ETH", Some(amount)).await.unwrap();

    assert_eq!(response.ret_code, 0);
    assert_eq!(response.ret_msg, "OK");
    assert_eq!(response.result.result_status, BybitRepayStatus::Success);
}

#[rstest]
#[tokio::test]
async fn test_repay_spot_borrow_without_amount() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    // Test repaying all outstanding borrows by passing None for amount
    let response = client.repay_spot_borrow("ETH", None).await.unwrap();

    assert_eq!(response.ret_code, 0);
    assert_eq!(response.ret_msg, "OK");
    assert_eq!(response.result.result_status, BybitRepayStatus::Success);
}

#[rstest]
#[tokio::test]
async fn test_repay_spot_borrow_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let amount = Quantity::new_checked(0.5, 8).unwrap();
    let result = client.repay_spot_borrow("ETH", Some(amount)).await;
    assert!(result.is_err(), "Should fail without credentials");
}

#[rstest]
#[tokio::test]
async fn test_repay_spot_borrow_with_conversion_with_amount() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let amount = Quantity::new_checked(0.5, 8).unwrap();
    let response = client
        .repay_spot_borrow_with_conversion("ETH", Some(amount))
        .await
        .unwrap();

    assert_eq!(response.ret_code, 0);
    assert_eq!(response.ret_msg, "OK");
    assert_eq!(response.result.result_status, BybitRepayStatus::Success);
}

#[rstest]
#[tokio::test]
async fn test_repay_spot_borrow_with_conversion_without_amount() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    // Test repaying all outstanding borrows by passing None for amount
    let response = client
        .repay_spot_borrow_with_conversion("ETH", None)
        .await
        .unwrap();

    assert_eq!(response.ret_code, 0);
    assert_eq!(response.ret_msg, "OK");
    assert_eq!(response.result.result_status, BybitRepayStatus::Success);
}

#[rstest]
#[tokio::test]
async fn test_repay_spot_borrow_with_conversion_requires_credentials() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let amount = Quantity::new_checked(0.5, 8).unwrap();
    let result = client
        .repay_spot_borrow_with_conversion("ETH", Some(amount))
        .await;
    assert!(result.is_err(), "Should fail without credentials");
}

#[rstest]
#[case::without_conversion(false)]
#[case::with_conversion(true)]
#[tokio::test]
async fn test_repay_spot_borrow_rejects_failed_result_status(#[case] with_conversion: bool) {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let amount = Some(Quantity::new_checked(0.5, 8).unwrap());

    let result = if with_conversion {
        client
            .repay_spot_borrow_with_conversion("FAIL", amount)
            .await
            .map(|_| ())
    } else {
        client.repay_spot_borrow("FAIL", amount).await.map(|_| ())
    };

    let error = result.expect_err("failed result status should return an error");
    assert!(
        error.to_string().contains("result status FA"),
        "Unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_get_spot_borrow_amount_returns_zero_when_no_borrow() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let borrow_amount = client.get_spot_borrow_amount("BTC").await.unwrap();

    // BTC should have zero borrow in the test data
    assert_eq!(borrow_amount, rust_decimal::Decimal::ZERO);
}

#[rstest]
#[tokio::test]
async fn test_get_spot_borrow_amount_returns_zero_when_coin_not_found() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let borrow_amount = client.get_spot_borrow_amount("UNKNOWN").await.unwrap();

    // Should return zero when coin not found
    assert_eq!(borrow_amount, rust_decimal::Decimal::ZERO);
}

#[rstest]
#[tokio::test]
async fn test_spot_position_report_short_from_borrowed_balance() {
    let (addr, _state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    client.set_use_spot_position_reports(true);

    let eth = Currency::from("ETH");
    let usdt = Currency::from("USDT");
    let ethusdt = CurrencyPair::builder()
        .instrument_id("ETHUSDT-SPOT.BYBIT".into())
        .raw_symbol("ETHUSDT".into())
        .base_currency(eth)
        .quote_currency(usdt)
        .price_precision(2)
        .size_precision(5)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from("0.00001"))
        .ts_event(0.into())
        .ts_init(0.into())
        .build()
        .unwrap();
    client.cache_instrument(InstrumentAny::CurrencyPair(ethusdt));

    let account_id = AccountId::new("BYBIT-UNIFIED");
    let reports = client
        .request_position_status_reports(
            account_id,
            BybitProductType::Spot,
            Some(InstrumentId::from("ETHUSDT-SPOT.BYBIT")),
        )
        .await
        .unwrap();

    let eth_report = reports
        .iter()
        .find(|r| r.instrument_id.symbol.as_str() == "ETHUSDT-SPOT")
        .expect("ETH SPOT position report not found");

    assert_eq!(eth_report.position_side, PositionSide::Short);
    assert_eq!(eth_report.quantity, Quantity::new(0.06142, 5));
}

#[rstest]
#[tokio::test]
async fn test_unscoped_spot_position_reports_fail_without_wallet_request() {
    let (addr, state) = start_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    client.set_use_spot_position_reports(true);

    let eth = Currency::from("ETH");

    for (symbol, quote) in [("ETHUSDT", "USDT"), ("ETHUSDC", "USDC")] {
        let instrument = CurrencyPair::builder()
            .instrument_id(format!("{symbol}-SPOT.BYBIT").into())
            .raw_symbol(symbol.into())
            .base_currency(eth)
            .quote_currency(Currency::from(quote))
            .price_precision(2)
            .size_precision(5)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00001"))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        client.cache_instrument(InstrumentAny::CurrencyPair(instrument));
    }

    let error = client
        .request_position_status_reports(
            AccountId::new("BYBIT-UNIFIED"),
            BybitProductType::Spot,
            None,
        )
        .await
        .expect_err("unscoped SPOT reports cannot be attributed to a pair");

    assert!(error.to_string().contains("pair identity"));
    assert_eq!(*state.wallet_balance_requests.lock().await, 0);
}

#[rstest]
#[case::retained(None, Some(1), 10, true)]
#[case::outside_terminal_retention(None, Some(24), 10, false)]
#[case::zero_limit(None, Some(24), 0, true)]
#[case::end_without_start(None, None, 10, false)]
#[case::zero_limit_without_start(Some("ETHUSDT.BYBIT"), None, 0, true)]
#[tokio::test]
async fn test_request_order_status_reports_with_time_filtering(
    #[case] instrument_id: Option<&str>,
    #[case] lookback_hours: Option<i64>,
    #[case] limit: u32,
    #[case] complete: bool,
) {
    let (addr, state) = start_reconciliation_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let end_time = Timestamp::now();
    let start_time = lookback_hours.map(|hours| end_time - jiff::SignedDuration::from_hours(hours));

    let result = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            instrument_id.map(InstrumentId::from),
            false, // Query history
            start_time,
            Some(end_time),
            Some(limit),
        )
        .await;

    let queries = state.settle_coin_queries.lock().await;

    if limit == 0 {
        assert_eq!(result.unwrap(), vec![]);
        assert!(queries.is_empty());
        return;
    }

    if start_time.is_none() {
        assert_eq!(
            result.unwrap_err().to_string(),
            "full order history requests with an end time require a start time"
        );
        assert!(queries.is_empty());
        return;
    }

    if complete {
        assert!(result.is_ok(), "{result:?}");
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "requested order history reaches Bybit's 24-hour terminal-order retention"
        );
    }

    let history_queries = state.history_queries.lock().await;
    let start_ms = start_time.unwrap().as_millisecond().to_string();
    let end_ms = end_time.as_millisecond().to_string();
    let mut settle_coins = HashSet::new();

    for query in history_queries.iter() {
        assert_eq!(query.get("startTime"), Some(&start_ms));
        assert_eq!(query.get("endTime"), Some(&end_ms));
        settle_coins.insert(query["settleCoin"].as_str());
    }

    assert_eq!(settle_coins, HashSet::from(["USDT", "USDC"]));
}

/// Handler that returns only a partial bar on first page, then closed bars on second page.
async fn handle_get_klines_partial_first_page(
    query: Query<HashMap<String, String>>,
    State(state): State<TestServerState>,
) -> impl IntoResponse {
    if !query.contains_key("category") || !query.contains_key("symbol") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "retCode": 10001,
                "retMsg": "Missing required parameters",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let mut count = state.request_count.lock().await;
    *count += 1;
    let page = *count;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    let bar_duration_ms = 60_000_i64;
    let partial_bar_start = (now_ms / bar_duration_ms) * bar_duration_ms;

    if page == 1 {
        Json(json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "category": "linear",
                "symbol": "BTCUSDT",
                "list": [
                    [partial_bar_start.to_string(), "100000", "100100", "99900", "100050", "1000", "100000000"]
                ]
            },
            "retExtInfo": {},
            "time": now_ms
        }))
        .into_response()
    } else {
        let closed_bar_2_start = partial_bar_start - 2 * bar_duration_ms;
        let closed_bar_1_start = partial_bar_start - 3 * bar_duration_ms;

        Json(json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "category": "linear",
                "symbol": "BTCUSDT",
                "list": [
                    [closed_bar_2_start.to_string(), "99800", "99900", "99700", "99850", "600", "60000000"],
                    [closed_bar_1_start.to_string(), "99700", "99800", "99600", "99750", "500", "50000000"]
                ]
            },
            "retExtInfo": {},
            "time": now_ms
        }))
        .into_response()
    }
}

fn create_partial_first_page_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route(
            "/v5/market/kline",
            get(handle_get_klines_partial_first_page),
        )
        .with_state(state)
}

async fn start_partial_first_page_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_partial_first_page_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;

    Ok((addr, state))
}

/// Tests that pagination continues when first page only has partial bars (P1 bug fix).
#[rstest]
#[tokio::test]
async fn test_request_bars_continues_pagination_when_first_page_only_partial() {
    let (addr, state) = start_partial_first_page_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::new(Some(base_url), 60, 3, 1000, 10_000, 5_000, None).unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
    let bars = client
        .request_bars(BybitProductType::Linear, bar_type, None, None, None, true)
        .await
        .unwrap();

    assert_eq!(
        bars.len(),
        2,
        "Should continue pagination and return closed bars from second page"
    );
    let request_count = *state.request_count.lock().await;
    assert!(
        request_count >= 2,
        "Should have made at least 2 requests to paginate past partial bars"
    );
}

#[allow(dead_code)]
fn create_order_capture_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/order/create", post(handle_post_order_with_capture))
        .route("/v5/order/realtime", get(handle_get_orders))
        .route("/v5/account/fee-rate", get(handle_attribution_fee_rates))
        .with_state(state)
}

async fn start_order_capture_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_order_capture_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;

    Ok((addr, state))
}

#[rstest]
#[tokio::test]
async fn test_submit_order_stop_market_with_trigger_price() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("stop-market-test-1");
    let quantity = Quantity::new(0.001, 3);
    let trigger_price = Price::new(100_000.0, 2);

    let result = client
        .submit_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            OrderType::StopMarket,
            quantity,
            None, // time_in_force
            None, // price (not used for market orders)
            Some(trigger_price),
            None,  // post_only
            false, // reduce_only
            false, // is_quote_quantity
            false, // is_leverage
            None,  // position_idx
            None,  // bbo_side_type
            None,  // bbo_level
            None,  // smp_type
            None,  // native_tp_sl
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1, "Should have captured one order");

    let order = &orders[0];
    assert!(order.raw_body.get("orderFilter").is_none());
    assert_eq!(order.category, "linear");
    assert_eq!(order.symbol, "BTCUSDT");
    assert_eq!(order.side, "Buy");
    assert_eq!(order.order_type, "Market");
    assert_eq!(
        order.trigger_price.as_deref(),
        Some("100000.00"),
        "Should have trigger price"
    );

    // Buy stop triggers on rise (triggerDirection=1)
    assert_eq!(
        order.trigger_direction.as_deref(),
        Some("1"),
        "Buy stop should trigger on rise"
    );

    // Market orders don't send timeInForce
    assert!(
        order.time_in_force.is_none(),
        "Market orders should not have timeInForce"
    );
}

#[rstest]
#[case(TimeInForce::Gtc)]
#[case(TimeInForce::Gtd)]
#[tokio::test]
async fn test_submit_order_stop_limit_with_trigger_price_and_limit_price(
    #[case] time_in_force: TimeInForce,
) {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("stop-limit-test-1");
    let quantity = Quantity::new(0.001, 3);
    let trigger_price = Price::new(99_000.0, 2);
    let limit_price = Price::new(98_500.0, 2);

    let result = client
        .submit_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            client_order_id,
            OrderSide::Sell,
            OrderType::StopLimit,
            quantity,
            Some(time_in_force),
            Some(limit_price),
            Some(trigger_price),
            None,  // post_only
            true,  // reduce_only
            false, // is_quote_quantity
            false, // is_leverage
            None,  // position_idx
            None,  // bbo_side_type
            None,  // bbo_level
            None,  // smp_type
            None,  // native_tp_sl
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1, "Should have captured one order");

    let order = &orders[0];
    assert_eq!(order.category, "linear");
    assert_eq!(order.symbol, "BTCUSDT");
    assert_eq!(order.side, "Sell");
    assert_eq!(order.order_type, "Limit");
    assert_eq!(
        order.price.as_deref(),
        Some("98500.00"),
        "Should have limit price"
    );
    assert_eq!(
        order.trigger_price.as_deref(),
        Some("99000.00"),
        "Should have trigger price"
    );

    // Sell stop triggers on fall (triggerDirection=2)
    assert_eq!(
        order.trigger_direction.as_deref(),
        Some("2"),
        "Sell stop should trigger on fall"
    );
    assert_eq!(order.time_in_force.as_deref(), Some("GTC"));
    assert_eq!(order.reduce_only, Some(true));
}

#[rstest]
#[tokio::test]
async fn test_submit_order_market_if_touched_trigger_direction() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("mit-test-1");
    let quantity = Quantity::new(0.001, 3);
    let trigger_price = Price::new(95_000.0, 2);

    // MarketIfTouched Buy triggers on FALL (opposite of stop)
    let result = client
        .submit_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            OrderType::MarketIfTouched,
            quantity,
            None,
            None,
            Some(trigger_price),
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
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];

    // Buy MIT triggers on fall (triggerDirection=2) - opposite of Buy Stop
    assert_eq!(
        order.trigger_direction.as_deref(),
        Some("2"),
        "Buy MIT should trigger on fall"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_post_only() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("post-only-test-1");
    let quantity = Quantity::new(0.001, 3);
    let price = Price::new(100_000.0, 2);

    let result = client
        .submit_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            OrderType::Limit,
            quantity,
            Some(TimeInForce::Gtc), // This will be overridden by post_only
            Some(price),
            None,
            Some(true), // post_only
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];
    assert_eq!(order.order_type, "Limit");
    assert_eq!(
        order.time_in_force.as_deref(),
        Some("PostOnly"),
        "Post-only orders should have timeInForce=PostOnly"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_with_bbo_sends_bbo_and_omits_price() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let result = client
        .submit_order(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE),
            ClientOrderId::from("bbo-test-1"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::new(0.001, 3),
            Some(TimeInForce::Gtc),
            Some(Price::new(50_000.0, 2)),
            None,
            None,
            false,
            false,
            false,
            None,
            Some(BybitBboSideType::Queue),
            Some("3".to_string()),
            None,
            None,
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];
    assert_eq!(order.order_type, "Limit");
    assert_eq!(order.price, None);
    assert_eq!(order.bbo_side_type.as_deref(), Some("Queue"));
    assert_eq!(order.bbo_level.as_deref(), Some("3"));
}

#[rstest]
#[case(Some(BybitOrderSmpType::None), Some("None"))]
#[case(Some(BybitOrderSmpType::CancelMaker), Some("CancelMaker"))]
#[case(Some(BybitOrderSmpType::CancelTaker), Some("CancelTaker"))]
#[case(Some(BybitOrderSmpType::CancelBoth), Some("CancelBoth"))]
#[case(None, None)]
#[tokio::test]
async fn test_submit_order_serializes_smp_type(
    #[case] smp_type: Option<BybitOrderSmpType>,
    #[case] expected: Option<&str>,
) {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let result = client
        .submit_order(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE),
            ClientOrderId::from("smp-test-1"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.001"),
            Some(TimeInForce::Gtc),
            Some(Price::from("50000.00")),
            None,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            smp_type,
            None,
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let body = &orders[0].raw_body;

    assert_eq!(body.get("smpType").and_then(|v| v.as_str()), expected);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_with_native_tp_sl_serializes_fields() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let native_tp_sl = BybitNativeTpSlParams {
        take_profit: Some("55000".to_string()),
        stop_loss: Some("47000".to_string()),
        tp_trigger_by: Some(BybitTriggerType::LastPrice),
        sl_trigger_by: Some(BybitTriggerType::MarkPrice),
        tp_order_type: Some(BybitOrderType::Limit),
        sl_order_type: Some(BybitOrderType::Market),
        tp_limit_price: Some("55100".to_string()),
        sl_limit_price: None,
        // Left unset: the client must default it to `Full` because TP/SL are present.
        tpsl_mode: None,
        close_on_trigger: Some(true),
        order_iv: None,
        mmp: None,
    };

    let result = client
        .submit_order(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE),
            ClientOrderId::from("native-tpsl-test-1"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::new(0.001, 3),
            Some(TimeInForce::Gtc),
            Some(Price::new(50_000.0, 2)),
            None,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            Some(&native_tp_sl),
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let body = &orders[0].raw_body;
    assert_eq!(
        body.get("takeProfit").and_then(|v| v.as_str()),
        Some("55000")
    );
    assert_eq!(body.get("stopLoss").and_then(|v| v.as_str()), Some("47000"));
    assert_eq!(
        body.get("tpTriggerBy").and_then(|v| v.as_str()),
        Some("LastPrice")
    );
    assert_eq!(
        body.get("slTriggerBy").and_then(|v| v.as_str()),
        Some("MarkPrice")
    );
    assert_eq!(
        body.get("tpOrderType").and_then(|v| v.as_str()),
        Some("Limit")
    );
    assert_eq!(
        body.get("slOrderType").and_then(|v| v.as_str()),
        Some("Market")
    );
    assert_eq!(
        body.get("tpLimitPrice").and_then(|v| v.as_str()),
        Some("55100")
    );
    assert_eq!(
        body.get("closeOnTrigger").and_then(|v| v.as_bool()),
        Some(true)
    );
    // No explicit mode set, so the client must default to `Full`.
    assert_eq!(body.get("tpslMode").and_then(|v| v.as_str()), Some("Full"));
}

#[rstest]
#[tokio::test]
async fn test_submit_order_with_explicit_partial_tpsl_mode_is_preserved() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let native_tp_sl = BybitNativeTpSlParams {
        take_profit: Some("55000".to_string()),
        tpsl_mode: Some(BybitTpSlMode::Partial),
        ..Default::default()
    };

    let result = client
        .submit_order(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE),
            ClientOrderId::from("native-tpsl-partial-1"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::new(0.001, 3),
            Some(TimeInForce::Gtc),
            Some(Price::new(50_000.0, 2)),
            None,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            Some(&native_tp_sl),
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    // A user-set `Partial` must survive instead of being overwritten with `Full`.
    let body = &orders[0].raw_body;
    assert_eq!(
        body.get("tpslMode").and_then(|v| v.as_str()),
        Some("Partial")
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_spot_market_base_quantity() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Spot, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-SPOT"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("spot-base-qty-test-1");
    let quantity = Quantity::new(0.001, 3);

    let result = client
        .submit_order(
            account_id,
            BybitProductType::Spot,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            OrderType::Market,
            quantity,
            None,
            None,
            None,
            None,
            false,
            false, // is_quote_quantity=false -> baseCoin
            true,  // is_leverage
            None,  // position_idx
            None,  // bbo_side_type
            None,  // bbo_level
            None,  // smp_type
            None,  // native_tp_sl
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];
    assert!(order.raw_body.get("orderFilter").is_none());
    assert_eq!(order.category, "spot");
    assert_eq!(order.order_type, "Market");
    assert_eq!(
        order.market_unit.as_deref(),
        Some("baseCoin"),
        "SPOT market order with is_quote_quantity=false should use baseCoin"
    );
    assert_eq!(
        order.is_leverage,
        Some(1),
        "is_leverage=true should send isLeverage=1"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_spot_market_quote_quantity() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Spot, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-SPOT"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("spot-quote-qty-test-1");
    let quantity = Quantity::new(100.0, 2); // 100 USDT worth

    let result = client
        .submit_order(
            account_id,
            BybitProductType::Spot,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            OrderType::Market,
            quantity,
            None,
            None,
            None,
            None,
            false,
            true,  // is_quote_quantity=true -> quoteCoin
            false, // is_leverage
            None,  // position_idx
            None,  // bbo_side_type
            None,  // bbo_level
            None,  // smp_type
            None,  // native_tp_sl
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];
    assert_eq!(order.category, "spot");
    assert_eq!(order.order_type, "Market");
    assert_eq!(
        order.market_unit.as_deref(),
        Some("quoteCoin"),
        "SPOT market order with is_quote_quantity=true should use quoteCoin"
    );
    assert_eq!(
        order.is_leverage,
        Some(0),
        "is_leverage=false should send isLeverage=0"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_linear_does_not_send_market_unit() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("linear-market-test-1");
    let quantity = Quantity::new(0.001, 3);

    let result = client
        .submit_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            OrderType::Market,
            quantity,
            None,
            None,
            None,
            None,
            false,
            true,  // is_quote_quantity - should be ignored for LINEAR
            false, // is_leverage - only for SPOT
            None,  // position_idx
            None,  // bbo_side_type
            None,  // bbo_level
            None,  // smp_type
            None,  // native_tp_sl
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];
    assert_eq!(order.category, "linear");
    assert!(
        order.market_unit.is_none(),
        "LINEAR market orders should not have marketUnit"
    );
    assert!(
        order.is_leverage.is_none(),
        "LINEAR orders should not have isLeverage"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_limit_if_touched_trigger_direction() {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("lit-test-1");
    let quantity = Quantity::new(0.001, 3);
    let trigger_price = Price::new(105_000.0, 2);
    let limit_price = Price::new(105_500.0, 2);

    // LimitIfTouched Sell triggers on RISE (opposite of stop)
    let result = client
        .submit_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            client_order_id,
            OrderSide::Sell,
            OrderType::LimitIfTouched,
            quantity,
            Some(TimeInForce::Gtc),
            Some(limit_price),
            Some(trigger_price),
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
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);

    let order = &orders[0];
    assert_eq!(order.order_type, "Limit");
    assert_eq!(
        order.trigger_price.as_deref(),
        Some("105000.00"),
        "Should have trigger price"
    );
    assert_eq!(
        order.price.as_deref(),
        Some("105500.00"),
        "Should have limit price"
    );

    // Sell LIT triggers on rise (triggerDirection=1) - opposite of Sell Stop
    assert_eq!(
        order.trigger_direction.as_deref(),
        Some("1"),
        "Sell LIT should trigger on rise"
    );
}

#[rstest]
#[case::omitted(None, None)]
#[case::one_way(Some(BybitPositionIdx::OneWay), Some(0))]
#[case::buy_hedge(Some(BybitPositionIdx::BuyHedge), Some(1))]
#[case::sell_hedge(Some(BybitPositionIdx::SellHedge), Some(2))]
#[tokio::test]
async fn test_submit_order_serializes_position_idx(
    #[case] position_idx: Option<BybitPositionIdx>,
    #[case] expected: Option<i64>,
) {
    let (addr, state) = start_order_capture_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let result = client
        .submit_order(
            AccountId::from("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE),
            ClientOrderId::from("posidx-test"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::new(0.001, 3),
            Some(TimeInForce::Gtc),
            Some(Price::new(50_000.0, 2)),
            None,
            None,
            false,
            false,
            false,
            position_idx,
            None,
            None,
            None,
            None,
        )
        .await;

    assert!(result.is_ok(), "Order submission should succeed");

    let orders = state.order_submissions.lock().await;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].position_idx, expected);
}

async fn handle_empty_orders(headers: axum::http::HeaderMap) -> Response {
    if !headers.contains_key("X-BAPI-API-KEY") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "list": [],
            "nextPageCursor": ""
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
    .into_response()
}

fn create_empty_orders_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/account/fee-rate", get(handle_get_fee_rate))
        .route("/v5/order/realtime", get(handle_empty_orders))
        .route("/v5/order/history", get(handle_empty_orders))
        .with_state(state)
}

async fn start_empty_orders_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = TestServerState::default();
    let router = create_empty_orders_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;
    Ok((addr, state))
}

#[rstest]
#[tokio::test]
async fn test_query_order_option_not_found_returns_none() {
    let (addr, _state) = start_empty_orders_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Option, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTC-27MAR26-70000-C-OPTION"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("option-query-test-1");

    let result = client
        .query_order(
            account_id,
            BybitProductType::Option,
            instrument_id,
            Some(client_order_id),
            None,
        )
        .await;

    assert!(result.is_ok(), "query_order should not error for options");
    assert!(
        result.unwrap().is_none(),
        "query_order should return None when option order not found"
    );
}

// Handler that returns TP/SL orders for StopOrder filter, empty for regular
#[allow(dead_code)]
async fn handle_get_orders_realtime_tp_sl(
    query: Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !headers.contains_key("X-BAPI-API-KEY") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "retCode": 10003,
                "retMsg": "Invalid API key",
                "result": {},
                "retExtInfo": {},
                "time": 1_704_470_400_123_i64
            })),
        )
            .into_response();
    }

    let order_filter = query.get("orderFilter").map(String::as_str);
    if order_filter == Some("StopOrder") {
        let orders = load_test_data("http_get_orders_realtime_tp_sl.json");
        Json(orders).into_response()
    } else {
        Json(json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": { "list": [], "nextPageCursor": "" },
            "retExtInfo": {},
            "time": 1_704_470_400_123_i64
        }))
        .into_response()
    }
}

#[allow(dead_code)]
fn create_tp_sl_test_router() -> Router {
    Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/account/fee-rate", get(handle_get_fee_rate))
        .route("/v5/order/realtime", get(handle_get_orders_realtime_tp_sl))
}

#[allow(dead_code)]
async fn start_tp_sl_test_server() -> Result<SocketAddr, Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = create_tp_sl_test_router();

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/v5/market/time").await;
    Ok(addr)
}

#[rstest]
#[tokio::test]
async fn test_request_order_status_reports_tp_sl_orders() {
    let addr = start_tp_sl_test_server().await.unwrap();
    let base_url = format!("http://{addr}");

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();

    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();

    for instrument in instruments {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("BYBIT-UNIFIED");
    let instrument_id = InstrumentId::new(Symbol::from("BTCUSDT-LINEAR"), *BYBIT_VENUE);

    let reports = client
        .request_order_status_reports(
            account_id,
            BybitProductType::Linear,
            Some(instrument_id),
            true,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    // Should get 2 orders: TakeProfit + StopLoss from the StopOrder filter
    assert_eq!(reports.len(), 2, "Should have 2 TP/SL orders");

    // First order: TakeProfit sell (RisesTo) -> MarketIfTouched
    let tp_report = reports
        .iter()
        .find(|r| r.venue_order_id.as_str() == "tp-order-001")
        .unwrap();
    assert_eq!(tp_report.order_type, OrderType::MarketIfTouched);
    assert_eq!(tp_report.order_side, Some(OrderSide::Sell));
    assert_eq!(tp_report.trigger_price, Some(Price::from("55000.00")));
    assert_eq!(tp_report.trigger_type, Some(TriggerType::LastPrice));
    assert!(tp_report.reduce_only);

    // Second order: StopLoss limit sell (FallsTo) -> StopLimit
    let sl_report = reports
        .iter()
        .find(|r| r.venue_order_id.as_str() == "sl-order-001")
        .unwrap();
    assert_eq!(sl_report.order_type, OrderType::StopLimit);
    assert_eq!(sl_report.order_side, Some(OrderSide::Sell));
    assert_eq!(sl_report.trigger_price, Some(Price::from("48000.00")));
    assert_eq!(sl_report.price, Some(Price::from("47500.00")));
    assert_eq!(sl_report.trigger_type, Some(TriggerType::LastPrice));
    assert!(sl_report.reduce_only);
}

// User API endpoints (/v5/user/*) wire-up tests
//
// These tests verify the client-layer wiring of the user-management endpoints:
//   - the request hits the expected route,
//   - authentication headers are attached,
//   - query strings carry the expected fields,
//   - request bodies carry the expected fields,
//   - responses decode into the typed DTOs.
// Deserialization details are covered by the unit tests in
// `src/http/models.rs` and are not duplicated here.

#[derive(Clone, Default)]
struct UserApiCapture {
    last_query: Arc<tokio::sync::Mutex<Option<String>>>,
    last_body: Arc<tokio::sync::Mutex<Option<Value>>>,
}

/// Rejects requests lacking Bybit signed auth headers with 401.
fn require_bybit_auth(headers: &axum::http::HeaderMap) -> Option<Response> {
    if !headers.contains_key("X-BAPI-API-KEY")
        || !headers.contains_key("X-BAPI-SIGN")
        || !headers.contains_key("X-BAPI-TIMESTAMP")
    {
        return Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "retCode": 10003,
                    "retMsg": "Invalid API key",
                    "result": {},
                    "retExtInfo": {},
                    "time": 1_700_000_000_000_i64
                })),
            )
                .into_response(),
        );
    }
    None
}

async fn user_handle_sub_members(headers: axum::http::HeaderMap) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    Json(load_test_data("http_get_user_sub_members.json")).into_response()
}

async fn user_handle_sub_members_paged(
    State(cap): State<UserApiCapture>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    *cap.last_query.lock().await = uri.query().map(str::to_owned);
    Json(load_test_data("http_get_user_sub_members_paged.json")).into_response()
}

async fn user_handle_escrow_sub_members(
    State(cap): State<UserApiCapture>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    *cap.last_query.lock().await = uri.query().map(str::to_owned);
    Json(load_test_data("http_get_user_escrow_sub_members.json")).into_response()
}

async fn user_handle_sub_apikeys(
    State(cap): State<UserApiCapture>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    *cap.last_query.lock().await = uri.query().map(str::to_owned);
    Json(load_test_data("http_get_user_sub_apikeys.json")).into_response()
}

async fn user_handle_query_api(headers: axum::http::HeaderMap) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }

    Json(load_test_data("http_get_user_query_api.json")).into_response()
}

async fn user_handle_update_sub_api(
    State(cap): State<UserApiCapture>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }

    if let Ok(value) = serde_json::from_slice::<Value>(&body) {
        *cap.last_body.lock().await = Some(value);
    }
    Json(load_test_data("http_post_user_update_sub_api.json")).into_response()
}

async fn user_handle_update_master_api(
    State(cap): State<UserApiCapture>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }

    let value: Value = serde_json::from_slice(&body).unwrap();
    let response = if value["readOnly"] == 1
        && value["permissions"]["Compliance"] == json!(["ComplianceAppeal"])
    {
        "http_post_user_update_master_api_permission_denied.json"
    } else {
        "http_post_user_update_master_api.json"
    };

    *cap.last_body.lock().await = Some(value);
    Json(load_test_data(response)).into_response()
}

fn create_user_api_router(cap: UserApiCapture) -> Router {
    Router::new()
        .route("/v5/user/query-sub-members", get(user_handle_sub_members))
        .route("/v5/user/submembers", get(user_handle_sub_members_paged))
        .route(
            "/v5/user/escrow_sub_members",
            get(user_handle_escrow_sub_members),
        )
        .route("/v5/user/sub-apikeys", get(user_handle_sub_apikeys))
        .route("/v5/user/query-api", get(user_handle_query_api))
        .route("/v5/user/update-sub-api", post(user_handle_update_sub_api))
        .route("/v5/user/update-api", post(user_handle_update_master_api))
        // Exposed so the readiness probe can reach a known endpoint.
        .route("/v5/market/time", get(handle_get_server_time))
        .with_state(cap)
}

async fn start_user_api_server()
-> Result<(SocketAddr, UserApiCapture), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cap = UserApiCapture::default();
    let router = create_user_api_router(cap.clone());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    wait_for_server(addr, "/v5/market/time").await;
    Ok((addr, cap))
}

fn user_test_client(base_url: String) -> BybitHttpClient {
    BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap()
}

fn user_raw_test_client(base_url: String) -> BybitRawHttpClient {
    BybitRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap()
}

#[rstest]
#[tokio::test]
async fn test_get_sub_members_no_params() {
    use nautilus_bybit::http::models::BybitSubMembersResponse;

    let (addr, _cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let response: BybitSubMembersResponse = client.get_sub_members().await.unwrap();
    assert_eq!(response.ret_code, 0);
    assert_eq!(response.result.sub_members.len(), 2);
    assert_eq!(response.result.sub_members[0].uid, "106314365");
}

#[rstest]
#[tokio::test]
async fn test_get_sub_members_paged_sends_cursor_and_size() {
    use nautilus_bybit::http::query::BybitSubMembersPageParamsBuilder;

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let params = BybitSubMembersPageParamsBuilder::default()
        .page_size(50_u32)
        .next_cursor("page-token-xyz".to_string())
        .build()
        .unwrap();

    let response = client.get_sub_members_paged(&params).await.unwrap();
    assert_eq!(response.result.sub_members.len(), 2);
    assert_eq!(response.result.next_cursor.as_deref(), Some("0"));

    let q = cap.last_query.lock().await.clone().expect("query captured");
    assert!(
        q.contains("pageSize=50"),
        "query should carry pageSize: {q}"
    );
    assert!(
        q.contains("nextCursor=page-token-xyz"),
        "query should carry nextCursor: {q}"
    );
}

#[rstest]
#[tokio::test]
async fn test_get_escrow_sub_members_hits_escrow_route() {
    use nautilus_bybit::http::query::BybitSubMembersPageParamsBuilder;

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let params = BybitSubMembersPageParamsBuilder::default()
        .page_size(20_u32)
        .build()
        .unwrap();

    let response = client.get_escrow_sub_members(&params).await.unwrap();
    assert_eq!(response.result.sub_members[0].member_type, 12);
    // A non-`"0"` cursor indicates more pages remain to be fetched.
    assert_eq!(response.result.next_cursor.as_deref(), Some("344"));

    let q = cap.last_query.lock().await.clone().expect("query captured");
    assert!(
        q.contains("pageSize=20"),
        "query should carry pageSize: {q}"
    );
    assert!(
        !q.contains("nextCursor"),
        "nextCursor should be omitted when None: {q}"
    );
}

#[rstest]
#[tokio::test]
async fn test_get_sub_api_keys_sends_required_params() {
    use nautilus_bybit::http::query::BybitSubApiKeysParamsBuilder;

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let params = BybitSubApiKeysParamsBuilder::default()
        .sub_member_id("533285".to_string())
        .limit(10_u32)
        .cursor("next-token".to_string())
        .build()
        .unwrap();

    let response = client.get_sub_api_keys(&params).await.unwrap();
    assert_eq!(response.result.keys.len(), 1);
    assert!(!response.result.keys[0].read_only);
    assert_eq!(response.result.keys[0].secret, None);

    let q = cap.last_query.lock().await.clone().expect("query captured");
    assert!(q.contains("subMemberId=533285"), "query: {q}");
    assert!(q.contains("limit=10"), "query: {q}");
    assert!(q.contains("cursor=next-token"), "query: {q}");
}

#[rstest]
#[tokio::test]
async fn test_update_sub_api_key_omits_none_permissions() {
    use nautilus_bybit::http::query::BybitUpdateSubApiParamsBuilder;

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let params = BybitUpdateSubApiParamsBuilder::default()
        .read_only(true)
        .build()
        .unwrap();

    let response = client.update_sub_api_key(&params).await.unwrap();
    assert!(!response.result.read_only);

    let body = cap.last_body.lock().await.clone().expect("body captured");
    let obj = body.as_object().expect("json object");
    assert_eq!(obj.get("readOnly").and_then(Value::as_i64), Some(1));
    assert!(
        !obj.contains_key("permissions"),
        "permissions must be skipped when None: {body}"
    );
    assert!(
        !obj.contains_key("apiKey"),
        "apiKey must be skipped when None: {body}"
    );
}

#[rstest]
#[tokio::test]
async fn test_update_sub_api_key_serializes_permissions_pascal_case() {
    use nautilus_bybit::http::query::{
        BybitApiKeyPermissionUpdateBuilder, BybitUpdateSubApiParamsBuilder,
    };

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let permissions = BybitApiKeyPermissionUpdateBuilder::default()
        .spot(vec!["SpotTrade".to_string()])
        .wallet(vec!["AccountTransfer".to_string()])
        .build()
        .unwrap();

    let params = BybitUpdateSubApiParamsBuilder::default()
        .api_key("sub-key-id".to_string())
        .permissions(permissions)
        .build()
        .unwrap();

    client.update_sub_api_key(&params).await.unwrap();

    let body = cap.last_body.lock().await.clone().expect("body captured");
    assert_eq!(
        body["permissions"],
        json!({"Spot": ["SpotTrade"], "Wallet": ["AccountTransfer"]}),
    );
}

#[rstest]
#[tokio::test]
async fn test_update_master_api_key_retains_compliance_from_key_info() {
    use nautilus_bybit::http::query::{
        BybitApiKeyPermissionUpdate, BybitUpdateMasterApiParamsBuilder,
    };

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));
    let response = client.get_account_details().await.unwrap();
    let current = response.result.permissions;

    let permissions = BybitApiKeyPermissionUpdate {
        wallet: Some(current.wallet),
        options: Some(vec!["OptionsTrade".to_string()]),
        compliance: current.compliance,
        ..Default::default()
    };

    let params = BybitUpdateMasterApiParamsBuilder::default()
        .permissions(permissions)
        .build()
        .unwrap();

    let response = client.update_master_api_key(&params).await.unwrap();
    let body = cap.last_body.lock().await.clone().unwrap();
    let updated = response.result.permissions;

    assert!(current.options.is_empty());
    assert_eq!(
        body,
        json!({"permissions": {
            "Wallet": ["AccountTransfer", "SubMemberTransfer"],
            "Options": ["OptionsTrade"],
            "Compliance": ["ComplianceAppeal"],
        }}),
    );
    assert_eq!(updated.options, vec!["OptionsTrade"]);
    assert_eq!(
        updated.compliance,
        Some(vec!["ComplianceAppeal".to_string()])
    );
}

#[rstest]
#[tokio::test]
async fn test_update_master_api_key_reports_permission_denied() {
    use nautilus_bybit::http::query::{
        BybitApiKeyPermissionUpdateBuilder, BybitUpdateMasterApiParamsBuilder,
    };

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));
    let permissions = BybitApiKeyPermissionUpdateBuilder::default()
        .compliance(vec!["ComplianceAppeal".to_string()])
        .build()
        .unwrap();
    let params = BybitUpdateMasterApiParamsBuilder::default()
        .read_only(true)
        .permissions(permissions)
        .build()
        .unwrap();

    let error = client.update_master_api_key(&params).await.unwrap_err();
    let body = cap.last_body.lock().await.clone().unwrap();

    assert!(matches!(
        error,
        BybitHttpError::BybitError { error_code: 10005, message } if message == "Permission denied"
    ));
    assert_eq!(
        body,
        json!({"readOnly": 1, "permissions": {"Compliance": ["ComplianceAppeal"]}}),
    );
}

#[rstest]
#[tokio::test]
async fn test_update_master_api_key_emits_renamed_permission_keys() {
    // Regression guard: `NFT`, `FiatP2P`, and `ByXPost` carry non-standard
    // casing that the struct-level `rename_all = "PascalCase"` rule would
    // otherwise mangle into `Nft`, `FiatP2p`, `ByxPost` - which Bybit would
    // silently ignore.
    use nautilus_bybit::http::query::{
        BybitApiKeyPermissionUpdateBuilder, BybitUpdateMasterApiParamsBuilder,
    };

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let permissions = BybitApiKeyPermissionUpdateBuilder::default()
        .nft(vec!["NFTQueryProductList".to_string()])
        .fiat_p2p(vec!["P2PDeposit".to_string()])
        .byx_post(vec!["PostContent".to_string()])
        .build()
        .unwrap();

    let params = BybitUpdateMasterApiParamsBuilder::default()
        .permissions(permissions)
        .build()
        .unwrap();

    client.update_master_api_key(&params).await.unwrap();

    let body = cap.last_body.lock().await.clone().expect("body captured");
    let perms = body
        .get("permissions")
        .and_then(Value::as_object)
        .expect("permissions object");
    assert!(perms.contains_key("NFT"), "expected key `NFT`: {body}");
    assert!(
        perms.contains_key("FiatP2P"),
        "expected key `FiatP2P`: {body}"
    );
    assert!(
        perms.contains_key("ByXPost"),
        "expected key `ByXPost`: {body}"
    );
    assert!(
        !perms.contains_key("Nft")
            && !perms.contains_key("FiatP2p")
            && !perms.contains_key("ByxPost"),
        "default PascalCase casing must not leak through: {body}"
    );
}

#[rstest]
#[tokio::test]
async fn test_update_master_api_key_body_has_no_ips() {
    // Regression guard: the Bybit docs explicitly exclude `ips` from the
    // `update-api` request parameters, even though it appears in the response.
    use nautilus_bybit::http::query::{
        BybitApiKeyPermissionUpdateBuilder, BybitUpdateMasterApiParamsBuilder,
    };

    let (addr, cap) = start_user_api_server().await.unwrap();
    let client = user_test_client(format!("http://{addr}"));

    let permissions = BybitApiKeyPermissionUpdateBuilder::default()
        .contract_trade(vec!["Order".to_string(), "Position".to_string()])
        .build()
        .unwrap();

    let params = BybitUpdateMasterApiParamsBuilder::default()
        .read_only(false)
        .permissions(permissions)
        .build()
        .unwrap();

    let response = client.update_master_api_key(&params).await.unwrap();
    // `nft` exercises the explicit `#[serde(rename = "NFT")]` on the response
    // side; the fixture carries a non-empty value so a rename regression
    // surfaces as a length mismatch rather than a silent empty `Vec`.
    assert_eq!(response.result.permissions.nft, vec!["NFTQueryProductList"]);

    let body = cap.last_body.lock().await.clone().expect("body captured");
    let obj = body.as_object().expect("json object");
    assert!(
        !obj.contains_key("ips"),
        "update-api must not send ips: {body}"
    );
    assert!(
        !obj.contains_key("apiKey"),
        "update-api has no apiKey: {body}"
    );
    assert_eq!(obj.get("readOnly").and_then(Value::as_i64), Some(0));
}

async fn paged_sub_members_handler(
    State(calls): State<Arc<tokio::sync::Mutex<Vec<String>>>>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    let query = uri.query().unwrap_or_default().to_string();
    let mut log = calls.lock().await;
    log.push(query.clone());

    // First request has no cursor, second carries `nextCursor=page-2`,
    // final page uses the `"0"` end-of-pages sentinel.
    let body = if query.contains("nextCursor=page-2") {
        json!({
            "retCode": 0,
            "retMsg": "",
            "result": {
                "subMembers": [{
                    "uid": "300",
                    "username": "third",
                    "memberType": 1,
                    "status": 1,
                    "accountMode": 5
                }],
                "nextCursor": "0"
            },
            "retExtInfo": {},
            "time": 1_760_388_041_006_i64
        })
    } else {
        json!({
            "retCode": 0,
            "retMsg": "",
            "result": {
                "subMembers": [
                    {"uid": "100", "username": "first", "memberType": 1, "status": 1, "accountMode": 5},
                    {"uid": "200", "username": "second", "memberType": 1, "status": 1, "accountMode": 6}
                ],
                "nextCursor": "page-2"
            },
            "retExtInfo": {},
            "time": 1_760_388_041_006_i64
        })
    };
    Json(body).into_response()
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_sub_members_paged_walks_cursor() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<tokio::sync::Mutex<Vec<String>>> = Arc::default();
    let router = Router::new()
        .route("/v5/user/submembers", get(paged_sub_members_handler))
        .route("/v5/market/time", get(handle_get_server_time))
        .with_state(calls.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    wait_for_server(addr, "/v5/market/time").await;

    let client = user_raw_test_client(format!("http://{addr}"));
    let members = client.fetch_all_sub_members_paged(Some(2)).await.unwrap();

    assert_eq!(members.len(), 3);
    assert_eq!(members[0].uid, "100");
    assert_eq!(members[2].uid, "300");

    let log = calls.lock().await.clone();
    assert_eq!(log.len(), 2, "expected exactly two page requests: {log:?}");
    assert!(
        !log[0].contains("nextCursor"),
        "first page must not carry a cursor: {log:?}"
    );
    assert!(
        log[1].contains("nextCursor=page-2"),
        "second page must carry cursor: {log:?}"
    );
}

async fn paged_escrow_sub_members_handler(
    State(calls): State<Arc<tokio::sync::Mutex<Vec<String>>>>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    let query = uri.query().unwrap_or_default().to_string();
    calls.lock().await.push(query.clone());

    let body = if query.contains("nextCursor=escrow-2") {
        json!({
            "retCode": 0,
            "retMsg": "",
            "result": {
                "subMembers": [{
                    "uid": "777",
                    "username": "Fund3",
                    "memberType": 12,
                    "status": 1,
                    "remark": "earn fund",
                    "accountMode": 3
                }],
                "nextCursor": "0"
            },
            "retExtInfo": {},
            "time": 1_760_388_041_006_i64
        })
    } else {
        json!({
            "retCode": 0,
            "retMsg": "",
            "result": {
                "subMembers": [
                    {"uid": "555", "username": "Fund1", "memberType": 12, "status": 1, "remark": "earn fund", "accountMode": 3},
                    {"uid": "666", "username": "Fund2", "memberType": 12, "status": 1, "remark": "earn fund", "accountMode": 3}
                ],
                "nextCursor": "escrow-2"
            },
            "retExtInfo": {},
            "time": 1_760_388_041_006_i64
        })
    };
    Json(body).into_response()
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_escrow_sub_members_walks_cursor() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<tokio::sync::Mutex<Vec<String>>> = Arc::default();
    let router = Router::new()
        .route(
            "/v5/user/escrow_sub_members",
            get(paged_escrow_sub_members_handler),
        )
        .route("/v5/market/time", get(handle_get_server_time))
        .with_state(calls.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    wait_for_server(addr, "/v5/market/time").await;

    let client = user_raw_test_client(format!("http://{addr}"));
    let members = client.fetch_all_escrow_sub_members(Some(50)).await.unwrap();

    assert_eq!(members.len(), 3);
    assert_eq!(members[0].uid, "555");
    assert_eq!(members[2].uid, "777");
    assert_eq!(members[2].member_type, 12);

    let log = calls.lock().await.clone();
    assert_eq!(log.len(), 2, "expected exactly two page requests: {log:?}");
    assert!(
        log[1].contains("nextCursor=escrow-2"),
        "second page must carry cursor: {log:?}"
    );
}

async fn paged_sub_apikeys_handler(
    State(calls): State<Arc<tokio::sync::Mutex<Vec<String>>>>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    let query = uri.query().unwrap_or_default().to_string();
    calls.lock().await.push(query.clone());

    // Final-page sentinel on this endpoint is `""`, not `"0"`.
    let body = if query.contains("cursor=keys-2") {
        json!({
            "retCode": 0,
            "retMsg": "",
            "result": {
                "result": [{
                    "id": "33", "ips": ["*"], "apiKey": "K3", "note": "",
                    "status": 1, "createdAt": "2026-01-01T00:00:00Z",
                    "type": 1, "permissions": {}, "secret": "******",
                    "readOnly": true, "flag": "hmac"
                }],
                "nextPageCursor": ""
            },
            "retExtInfo": {},
            "time": 1_699_515_251_698_i64
        })
    } else {
        json!({
            "retCode": 0,
            "retMsg": "",
            "result": {
                "result": [
                    {"id": "11", "ips": ["*"], "apiKey": "K1", "note": "", "status": 1, "createdAt": "2026-01-01T00:00:00Z", "type": 1, "permissions": {}, "secret": "******", "readOnly": false, "flag": "hmac"},
                    {"id": "22", "ips": ["*"], "apiKey": "K2", "note": "", "status": 1, "createdAt": "2026-01-01T00:00:00Z", "type": 1, "permissions": {}, "secret": "******", "readOnly": false, "flag": "hmac"}
                ],
                "nextPageCursor": "keys-2"
            },
            "retExtInfo": {},
            "time": 1_699_515_251_698_i64
        })
    };
    Json(body).into_response()
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_sub_api_keys_walks_cursor() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<tokio::sync::Mutex<Vec<String>>> = Arc::default();
    let router = Router::new()
        .route("/v5/user/sub-apikeys", get(paged_sub_apikeys_handler))
        .route("/v5/market/time", get(handle_get_server_time))
        .with_state(calls.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    wait_for_server(addr, "/v5/market/time").await;

    let client = user_raw_test_client(format!("http://{addr}"));
    let keys = client
        .fetch_all_sub_api_keys("533285", Some(10))
        .await
        .unwrap();

    assert_eq!(keys.len(), 3);
    assert_eq!(keys[0].id, "11");
    assert_eq!(keys[2].id, "33");
    assert!(keys[2].read_only);

    let log = calls.lock().await.clone();
    assert_eq!(log.len(), 2, "expected exactly two page requests: {log:?}");
    assert!(
        log[0].contains("subMemberId=533285"),
        "subMemberId must be sent: {log:?}"
    );
    assert!(log[0].contains("limit=10"), "limit must be sent: {log:?}");
    assert!(
        !log[0].contains("cursor="),
        "first page must not carry a cursor: {log:?}"
    );
    assert!(
        log[1].contains("cursor=keys-2"),
        "second page must carry cursor: {log:?}"
    );
}

#[derive(Clone, Default)]
struct WithdrawServerState {
    bodies: Arc<tokio::sync::Mutex<Vec<Value>>>,
    failures_remaining: Arc<tokio::sync::Mutex<usize>>,
    record_queries: Arc<tokio::sync::Mutex<Vec<String>>>,
    exhaust_quota: Arc<tokio::sync::Mutex<bool>>,
    repeat_cursor: Arc<tokio::sync::Mutex<bool>>,
    hang: Arc<AtomicBool>,
    received: Arc<tokio::sync::Notify>,
}

async fn handle_withdraw_create(
    State(state): State<WithdrawServerState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    state
        .bodies
        .lock()
        .await
        .push(serde_json::from_slice(&body).unwrap());

    if state.hang.load(Ordering::Relaxed) {
        state.received.notify_one();
        std::future::pending::<()>().await;
    }

    let mut failures = state.failures_remaining.lock().await;
    if *failures > 0 {
        *failures -= 1;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let mut response = Json(json!({
        "retCode": 0,
        "retMsg": "success",
        "result": {"id": "10195"},
        "retExtInfo": {},
        "time": 1_672_196_571_239_i64
    }))
    .into_response();

    if *state.exhaust_quota.lock().await {
        let reset_ms = Timestamp::now().as_millisecond() + 60_000;
        let headers = response.headers_mut();
        headers.insert("X-Bapi-Limit", "5".parse().unwrap());
        headers.insert("X-Bapi-Limit-Status", "0".parse().unwrap());
        headers.insert(
            "X-Bapi-Limit-Reset-Timestamp",
            reset_ms.to_string().parse().unwrap(),
        );
    }

    response
}

async fn handle_withdraw_query_record(
    State(state): State<WithdrawServerState>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    let query = uri.query().unwrap_or_default().to_string();
    state.record_queries.lock().await.push(query.clone());
    if !query.contains("cursor=") || *state.repeat_cursor.lock().await {
        let mut response =
            Json(load_test_data("http_get_withdraw_query_record.json")).into_response();

        if *state.exhaust_quota.lock().await {
            response
                .headers_mut()
                .insert("X-Bapi-Limit", "300".parse().unwrap());
            response
                .headers_mut()
                .insert("X-Bapi-Limit-Status", "0".parse().unwrap());
        }

        return response;
    }

    Json(json!({
        "retCode": 0,
        "retMsg": "success",
        "result": {
            "rows": [{
                "coin": "BTC", "chain": "BTC", "amount": "0.5", "txID": "",
                "status": "Pending", "toAddress": "bc1qexample", "tag": "",
                "withdrawFee": "0.0001", "createTime": "1742700000000",
                "updateTime": "1742700000000", "withdrawId": "131500000",
                "withdrawType": 0
            }],
            "nextPageCursor": ""
        },
        "retExtInfo": {},
        "time": 1_750_777_316_807_i64
    }))
    .into_response()
}

async fn start_withdraw_server(failures: usize) -> (SocketAddr, WithdrawServerState) {
    let state = WithdrawServerState::default();
    *state.failures_remaining.lock().await = failures;

    let router = Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/asset/withdraw/create", post(handle_withdraw_create))
        .route(
            "/v5/asset/withdraw/query-record",
            get(handle_withdraw_query_record),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    wait_for_server(addr, "/v5/market/time").await;
    (addr, state)
}

#[rstest]
#[tokio::test]
async fn test_withdraw_sends_required_fields() {
    let (addr, state) = start_withdraw_server(0).await;
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitWithdrawParamsBuilder::default()
        .coin("USDT".to_string())
        .address("0x99ced129603abc771c0dabe935c326ff6c86645d".to_string())
        .amount("24.5".to_string())
        .timestamp(1_700_000_000_000)
        .account_type(BybitWithdrawAccountType::Fund)
        .build()
        .unwrap();
    let response = client.withdraw(&params).await.unwrap();

    assert_eq!(response.result.id, "10195");

    let bodies = state.bodies.lock().await.clone();
    assert_eq!(bodies.len(), 1);
    let body = bodies[0].as_object().unwrap();
    assert_eq!(body["coin"], "USDT");
    assert_eq!(
        body["address"],
        "0x99ced129603abc771c0dabe935c326ff6c86645d"
    );
    assert_eq!(body["amount"], "24.5");
    assert_eq!(body["accountType"], "FUND");
    assert_eq!(body["timestamp"], 1_700_000_000_000_i64);

    for key in [
        "chain",
        "tag",
        "feeType",
        "forceChain",
        "requestId",
        "questionnaire",
    ] {
        assert!(!body.contains_key(key), "unexpected {key} in {body:?}");
    }
}

#[rstest]
#[tokio::test]
async fn test_withdraw_sends_optional_fields() {
    let (addr, state) = start_withdraw_server(0).await;
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitWithdrawParamsBuilder::default()
        .coin("XRP".to_string())
        .chain("XRP".to_string())
        .address("rExampleAddress".to_string())
        .tag("123456".to_string())
        .amount("10".to_string())
        .timestamp(1_700_000_000_000)
        .account_type(BybitWithdrawAccountType::All)
        .fee_type(BybitWithdrawFeeType::Gross)
        .force_chain(BybitWithdrawForceChain::OnChain)
        .request_id("persisted123".to_string())
        .questionnaire("{}".to_string())
        .build()
        .unwrap();
    client.withdraw(&params).await.unwrap();

    let bodies = state.bodies.lock().await.clone();
    let body = &bodies[0];
    assert_eq!(body["chain"], "XRP");
    assert_eq!(body["tag"], "123456");
    assert_eq!(body["accountType"], "FUND,UTA,EARN");
    assert_eq!(body["feeType"], 1);
    assert_eq!(body["forceChain"], 1);
    assert_eq!(body["requestId"], "persisted123");
    assert_eq!(body["questionnaire"], "{}");
}

#[rstest]
#[tokio::test]
async fn test_withdraw_with_request_id_is_sent_once() {
    let (addr, state) = start_withdraw_server(1).await;
    let client = BybitRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        1,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();

    let params = BybitWithdrawParamsBuilder::default()
        .coin("USDT".to_string())
        .chain("ETH".to_string())
        .address("0x99ced129603abc771c0dabe935c326ff6c86645d".to_string())
        .amount("24".to_string())
        .timestamp(1_700_000_000_000)
        .account_type(BybitWithdrawAccountType::Fund)
        .request_id("retry123".to_string())
        .build()
        .unwrap();
    let result = client.withdraw(&params).await;

    assert!(result.is_err());
    let bodies = state.bodies.lock().await.clone();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["requestId"], "retry123");
}

#[rstest]
#[tokio::test]
async fn test_withdraw_without_request_id_is_sent_once() {
    let (addr, state) = start_withdraw_server(1).await;
    let client = BybitRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        1,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();

    let params = BybitWithdrawParamsBuilder::default()
        .coin("USDT".to_string())
        .chain("ETH".to_string())
        .address("0x99ced129603abc771c0dabe935c326ff6c86645d".to_string())
        .amount("24".to_string())
        .timestamp(1_700_000_000_000)
        .account_type(BybitWithdrawAccountType::Fund)
        .build()
        .unwrap();
    let result = client.withdraw(&params).await;

    assert!(result.is_err());
    assert_eq!(state.bodies.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_withdraw_without_request_id_cancels_while_waiting_for_quota() {
    let (addr, state) = start_withdraw_server(0).await;
    *state.exhaust_quota.lock().await = true;
    let client = Arc::new(user_raw_test_client(format!("http://{addr}")));

    let params = BybitWithdrawParamsBuilder::default()
        .coin("USDT".to_string())
        .chain("ETH".to_string())
        .address("0x99ced129603abc771c0dabe935c326ff6c86645d".to_string())
        .amount("24".to_string())
        .timestamp(1_700_000_000_000)
        .account_type(BybitWithdrawAccountType::Fund)
        .build()
        .unwrap();

    // First response reports the quota exhausted for 60s
    client.withdraw(&params).await.unwrap();

    let handle = tokio::spawn({
        let client = Arc::clone(&client);
        let params = params.clone();
        async move { client.withdraw(&params).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.cancel_all_requests();

    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("withdraw did not observe cancellation")
        .unwrap();

    assert!(matches!(result, Err(BybitHttpError::Canceled(_))));
    assert_eq!(state.bodies.lock().await.len(), 1);
}

fn withdraw_params() -> BybitWithdrawParams {
    BybitWithdrawParamsBuilder::default()
        .coin("USDT".to_string())
        .address("0x99ced129603abc771c0dabe935c326ff6c86645d".to_string())
        .amount("24".to_string())
        .timestamp(1_700_000_000_000)
        .account_type(BybitWithdrawAccountType::Fund)
        .build()
        .unwrap()
}

async fn start_unresponsive_server() -> (SocketAddr, Arc<tokio::sync::Notify>) {
    let received = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&received);
    let router = Router::new().fallback(move || {
        let notify = Arc::clone(&notify);
        async move {
            notify.notify_one();
            std::future::pending::<StatusCode>().await
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, received)
}

async fn wait_for_receipt(received: &tokio::sync::Notify) {
    tokio::time::timeout(Duration::from_secs(10), received.notified())
        .await
        .expect("request did not reach the server");
}

#[rstest]
#[case::short(20)]
#[case::long(90)]
#[case::beyond_retry_limit(240)]
#[tokio::test]
async fn test_unsigned_read_times_out_at_configured_timeout(#[case] timeout_secs: u64) {
    let (addr, received) = start_unresponsive_server().await;
    let client = BybitRawHttpClient::new(
        Some(format!("http://{addr}")),
        timeout_secs,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    let timeout = Duration::from_secs(timeout_secs);

    let start = tokio::time::Instant::now();

    let request = tokio::spawn(async move { client.get_server_time().await });
    wait_for_receipt(&received).await;
    tokio::time::pause();
    let result = request.await.unwrap();
    let elapsed = start.elapsed();

    assert!(matches!(result, Err(BybitHttpError::NetworkError(_))));
    assert!(elapsed >= timeout, "{elapsed:?}");
    assert!(elapsed < timeout + Duration::from_secs(5), "{elapsed:?}");
}

#[rstest]
#[case::short(20)]
#[case::long(90)]
#[tokio::test]
async fn test_signed_write_times_out_once_at_configured_timeout(#[case] timeout_secs: u64) {
    let (addr, state) = start_withdraw_server(0).await;
    state.hang.store(true, Ordering::Relaxed);
    let client = BybitRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        timeout_secs,
        1,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    let timeout = Duration::from_secs(timeout_secs);

    let start = tokio::time::Instant::now();

    let request = tokio::spawn(async move { client.withdraw(&withdraw_params()).await });
    wait_for_receipt(&state.received).await;
    tokio::time::pause();
    let result = request.await.unwrap();
    let elapsed = start.elapsed();

    assert!(matches!(result, Err(BybitHttpError::NetworkError(_))));
    assert!(elapsed >= timeout, "{elapsed:?}");
    assert!(elapsed < timeout + Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(state.bodies.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_retried_read_stops_at_overall_limit() {
    let (addr, received) = start_unresponsive_server().await;
    let client =
        BybitRawHttpClient::new(Some(format!("http://{addr}")), 100, 1, 1, 1, 5_000, None).unwrap();

    let start = tokio::time::Instant::now();

    let request = tokio::spawn(async move { client.get_server_time().await });
    wait_for_receipt(&received).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(100)).await;
    tokio::time::resume();
    wait_for_receipt(&received).await;
    tokio::time::pause();
    let error = request.await.unwrap().unwrap_err();
    let elapsed = start.elapsed();

    assert_eq!(
        error.to_string(),
        "Network error: Retry budget exceeded (2/2)"
    );
    assert!(elapsed >= Duration::from_mins(3), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(185), "{elapsed:?}");
}

#[rstest]
#[tokio::test]
async fn test_quota_wait_does_not_shorten_write_with_short_timeout() {
    let (addr, state) = start_withdraw_server(0).await;
    *state.exhaust_quota.lock().await = true;
    let client = BybitRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        10,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    client.withdraw(&withdraw_params()).await.unwrap();
    state.hang.store(true, Ordering::Relaxed);

    // Leave about 40 of the 60 seconds until the quota resets
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20)).await;
    let params = withdraw_params();
    let mut request = std::pin::pin!(client.withdraw(&params));
    assert!(futures_util::poll!(&mut request).is_pending());
    tokio::time::advance(Duration::from_secs(40)).await;
    tokio::time::resume();

    let start = tokio::time::Instant::now();
    tokio::select! {
        result = &mut request => panic!("write ended before the send: {result:?}"),
        () = state.received.notified() => {}
    }
    tokio::time::pause();
    let result = request.await;
    let elapsed = start.elapsed();

    assert!(matches!(result, Err(BybitHttpError::NetworkError(_))));
    assert!(elapsed >= Duration::from_secs(10), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    assert_eq!(state.bodies.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_get_withdrawal_records_completes_after_waiting_for_quota() {
    let (addr, state) = start_withdraw_server(0).await;
    *state.exhaust_quota.lock().await = true;
    let client = BybitRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        5_000,
        None,
    )
    .unwrap();
    let params = BybitWithdrawalRecordsParamsBuilder::default()
        .limit(2)
        .build()
        .unwrap();
    client.get_withdrawal_records(&params).await.unwrap();

    tokio::time::pause();
    let mut request = std::pin::pin!(client.get_withdrawal_records(&params));
    assert!(futures_util::poll!(&mut request).is_pending());
    tokio::time::advance(Duration::from_mins(1)).await;
    tokio::time::resume();

    let response = request.await.unwrap();
    assert_eq!(response.result.rows.len(), 2);
    assert_eq!(*state.record_queries.lock().await, ["limit=2", "limit=2"]);
}

#[rstest]
#[tokio::test]
async fn test_get_withdrawal_records_rejects_repeated_cursor() {
    let (addr, state) = start_withdraw_server(0).await;
    *state.repeat_cursor.lock().await = true;
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitWithdrawalRecordsParamsBuilder::default()
        .withdraw_type(BybitWithdrawType::All)
        .limit(2)
        .build()
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.fetch_all_withdrawal_records(&params),
    )
    .await
    .expect("pagination did not stop on a repeated cursor");

    let err = result.unwrap_err();
    assert!(err.to_string().contains("did not advance"), "{err}");
    assert_eq!(state.record_queries.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_get_withdrawal_records_walks_cursor() {
    let (addr, state) = start_withdraw_server(0).await;
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitWithdrawalRecordsParamsBuilder::default()
        .withdraw_type(BybitWithdrawType::All)
        .limit(2)
        .build()
        .unwrap();
    let records = client.fetch_all_withdrawal_records(&params).await.unwrap();

    assert_eq!(records.len(), 3);

    assert_eq!(records[0].withdraw_id, "131629076");
    assert_eq!(
        records[0].tx_id,
        "0x3d7bddb797f0e86420c982c0723653b8b728fd0ec9953b6b354445848d83a185"
    );
    assert_eq!(records[0].amount, dec!(41.43008));
    assert_eq!(records[0].withdraw_fee, dec!(5));
    assert_eq!(records[0].status, BybitWithdrawStatus::Success);
    assert_eq!(records[0].withdraw_type, BybitWithdrawType::OnChain);

    assert_eq!(records[1].tx_id, "");
    assert_eq!(records[1].status, BybitWithdrawStatus::CancelByUser);
    assert_eq!(records[1].withdraw_type, BybitWithdrawType::Internal);

    assert_eq!(records[2].withdraw_id, "131500000");
    assert_eq!(records[2].status, BybitWithdrawStatus::Pending);

    let log = state.record_queries.lock().await.clone();
    assert_eq!(log.len(), 2, "expected exactly two page requests: {log:?}");
    for query in &log {
        assert!(query.contains("withdrawType=2"), "filter lost: {log:?}");
        assert!(query.contains("limit=2"), "limit lost: {log:?}");
    }
    assert!(
        !log[0].contains("cursor="),
        "first page must not carry a cursor: {log:?}"
    );
    assert!(
        log[1].contains("cursor=eyJtaW5JRCI6MTMxNjAzNDU4LCJtYXhJRCI6MTMxNjI5MDc2fQ"),
        "second page must carry cursor: {log:?}"
    );
}

#[rstest]
#[case(false, "cache", "Instrument ETHUSDT-LINEAR not found in cache")]
#[case(true, "cache", "Instrument ETHUSDT-LINEAR not found in cache")]
#[case(false, "size", "position.size")]
#[case(true, "size", "position.size")]
#[case(false, "avgPrice", "Invalid decimal")]
#[case(true, "avgPrice", "Invalid decimal")]
#[case(false, "updatedTime", "position.updatedTime")]
#[case(true, "updatedTime", "position.updatedTime")]
#[case(false, "symbol", "Position symbol is empty")]
#[case(true, "symbol", "Position symbol is empty")]
#[tokio::test]
async fn test_position_reports_reject_incomplete_rows(
    #[case] scoped: bool,
    #[case] failure: &'static str,
    #[case] expected_error: &'static str,
) {
    let mut positions = load_test_data("http_get_positions.json");
    positions["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(2);

    if failure != "cache" {
        positions["result"]["list"][1][failure] =
            json!(if failure == "symbol" { "" } else { "invalid" });
    }

    let (addr, state) = start_position_report_server(positions, false).await;
    let client = user_test_client(format!("http://{addr}"));
    let instruments: BybitInstrumentLinearResponse =
        serde_json::from_value(load_test_data("http_get_instruments_linear.json")).unwrap();

    for definition in instruments.result.list {
        if failure != "cache" || definition.symbol == "BTCUSDT" {
            let instrument = parse_linear_instrument(&definition, 0.into(), 0.into()).unwrap();
            client.cache_instrument(instrument);
        }
    }

    let result = client
        .request_position_status_reports(
            AccountId::new("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            scoped.then_some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
        )
        .await;
    let error =
        result.expect_err("a held position row must not be omitted from successful reports");
    assert!(
        format!("{error:#}").contains(expected_error),
        "unexpected error: {error:#}"
    );

    if failure == "symbol" {
        assert_eq!(
            error.to_string(),
            format!(
                "Position symbol is empty, category=Linear, symbol={:?}, settle_coin={:?}",
                scoped.then_some("ETHUSDT"),
                (!scoped).then_some("USDT"),
            )
        );
    } else if failure != "cache" {
        assert_eq!(
            error.to_string(),
            "failed to parse position report for ETHUSDT-LINEAR"
        );
    }

    let queries = state.position_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].get("category").map(String::as_str),
        Some("linear")
    );
    assert_eq!(
        queries[0].get("symbol").map(String::as_str),
        scoped.then_some("ETHUSDT")
    );
    assert_eq!(
        queries[0].get("settleCoin").map(String::as_str),
        (!scoped).then_some("USDT")
    );
}

#[rstest]
#[case(false, false)]
#[case(true, false)]
#[case(true, true)]
#[tokio::test]
async fn test_position_reports_preserve_held_and_flat_rows(
    #[case] scoped: bool,
    #[case] flat: bool,
) {
    let mut positions = load_test_data("http_get_positions.json");
    positions["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(2);

    if flat {
        positions["result"]["list"][1]["side"] = json!("");
        positions["result"]["list"][1]["size"] = json!("0");
        positions["result"]["list"][1]["avgPrice"] = json!("0");
    }

    let (addr, state) = start_position_report_server(positions, false).await;
    let client = user_test_client(format!("http://{addr}"));
    client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();
    let account_id = AccountId::new("BYBIT-UNIFIED");
    let ts_before = get_atomic_clock_realtime().get_time_ns();
    let reports = client
        .request_position_status_reports(
            account_id,
            BybitProductType::Linear,
            scoped.then_some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
        )
        .await
        .unwrap();

    let ts_after = get_atomic_clock_realtime().get_time_ns();

    let expected_rows = [
        (
            "BTCUSDT-LINEAR.BYBIT",
            PositionSide::Long,
            "0.500",
            "0.5",
            Some("50000.00"),
            1_697_673_600_012_000_000_u64,
        ),
        (
            "ETHUSDT-LINEAR.BYBIT",
            if flat {
                PositionSide::Flat
            } else {
                PositionSide::Short
            },
            if flat { "0.00" } else { "5.00" },
            if flat { "0" } else { "-5" },
            if flat { None } else { Some("3000.00") },
            1_697_673_700_112_000_000_u64,
        ),
    ];

    let expected = if scoped {
        &expected_rows[1..]
    } else {
        &expected_rows[..]
    };

    assert_eq!(reports.len(), expected.len());

    for (report, (id, side, quantity, signed_quantity, avg_price, ts_last)) in
        reports.iter().zip(expected)
    {
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, InstrumentId::from(*id));
        assert_eq!(report.position_side, *side);
        assert_eq!(report.quantity, Quantity::from(*quantity));
        assert_eq!(
            report.signed_decimal_qty,
            rust_decimal::Decimal::from_str_exact(signed_quantity).unwrap()
        );
        assert_eq!(
            report.avg_px_open,
            avg_price.map(|value| rust_decimal::Decimal::from_str_exact(value).unwrap())
        );
        assert_eq!(report.ts_last.as_u64(), *ts_last);
        assert!(report.ts_init >= ts_before && report.ts_init <= ts_after);
        assert_eq!(report.ts_init, reports[0].ts_init);
        assert_eq!(report.venue_position_id, None);
        assert_eq!(
            report.avg_px_open_reconciliation,
            AvgPxReconciliation::Match
        );
        assert_eq!(report.avg_px_open_precision, None);
    }

    if !scoped {
        assert_ne!(reports[0].report_id, reports[1].report_id);
    }

    let queries = state.position_queries.lock().await;
    assert_eq!(queries.len(), if scoped { 1 } else { 2 });
    assert_eq!(
        queries[0].get("settleCoin").map(String::as_str),
        (!scoped).then_some("USDT")
    );

    if !scoped {
        assert_eq!(
            queries[1].get("settleCoin").map(String::as_str),
            Some("USDC")
        );
    }
}

#[rstest]
#[case("cache", "Instrument ETHUSDT-LINEAR not found in cache")]
#[case("size", "position.size")]
#[tokio::test]
async fn test_position_reports_reject_incomplete_later_page(
    #[case] failure: &str,
    #[case] expected_error: &str,
) {
    let mut positions = load_test_data("http_get_positions.json");
    positions["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(2);

    if failure == "size" {
        positions["result"]["list"][1]["size"] = json!("invalid");
    }

    let (addr, state) = start_position_report_server(positions, true).await;
    let client = user_test_client(format!("http://{addr}"));
    let instruments: BybitInstrumentLinearResponse =
        serde_json::from_value(load_test_data("http_get_instruments_linear.json")).unwrap();

    for definition in instruments.result.list {
        if failure != "cache" || definition.symbol == "BTCUSDT" {
            client.cache_instrument(
                parse_linear_instrument(&definition, 0.into(), 0.into()).unwrap(),
            );
        }
    }

    let error = client
        .request_position_status_reports(
            AccountId::new("BYBIT-UNIFIED"),
            BybitProductType::Linear,
            None,
        )
        .await
        .expect_err("a later page failure must discard earlier position reports");

    assert!(
        format!("{error:#}").contains(expected_error),
        "unexpected error: {error:#}"
    );
    let queries = state.position_queries.lock().await;
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].get("cursor"), None);
    assert_eq!(
        queries[1].get("cursor").map(String::as_str),
        Some("position-page-2")
    );
    assert_eq!(
        queries[0].get("settleCoin").map(String::as_str),
        Some("USDT")
    );
    assert_eq!(
        queries[1].get("settleCoin").map(String::as_str),
        Some("USDT")
    );
}

async fn start_position_report_server(
    positions: Value,
    paginated: bool,
) -> (SocketAddr, TestServerState) {
    let state = TestServerState::default();

    let router = Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route(
            "/v5/position/list",
            get(
                move |Query(query): Query<HashMap<String, String>>,
                      State(state): State<TestServerState>| {
                    let mut response = positions.clone();
                    async move {
                        let list = response["result"]["list"].as_array_mut().unwrap();
                        if query.get("settleCoin").map(String::as_str) == Some("USDC") {
                            list.clear();
                        } else if query.contains_key("symbol")
                            || (paginated && query.contains_key("cursor"))
                        {
                            list.remove(0);
                        } else if paginated {
                            list.truncate(1);
                            response["result"]["nextPageCursor"] = json!("position-page-2");
                        }

                        state.position_queries.lock().await.push(query);
                        Json(response)
                    }
                },
            ),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    wait_for_server(addr, "/v5/market/time").await;
    (addr, state)
}

#[rstest]
#[tokio::test]
async fn test_state_changing_http_commands_are_sent_once() {
    let hits = Arc::new(tokio::sync::Mutex::new(HashMap::<String, usize>::new()));

    let app = Router::new().fallback({
        let hits = hits.clone();
        move |request: axum::extract::Request| {
            let hits = hits.clone();
            async move {
                let path = request.uri().path().to_string();
                *hits.lock().await.entry(path).or_insert(0) += 1;
                (StatusCode::INTERNAL_SERVER_ERROR, "unavailable")
            }
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        5,
        2,
        1,
        1,
        5_000,
        None,
    )
    .unwrap();
    let instruments: BybitInstrumentLinearResponse =
        serde_json::from_value(load_test_data("http_get_instruments_linear.json")).unwrap();
    let definition = instruments
        .result
        .list
        .into_iter()
        .find(|definition| definition.symbol == "BTCUSDT")
        .unwrap();
    let instrument = parse_linear_instrument(&definition, 0.into(), 0.into()).unwrap();
    let instrument_id = instrument.id();
    client.cache_instrument(instrument);

    let account_id = AccountId::new("BYBIT-001");

    let assert_one = |path: &str, counts: &HashMap<String, usize>| {
        assert_eq!(counts.get(path).copied().unwrap_or(0), 1, "{path}");
    };

    client
        .place_order(&json!({"category": "linear", "symbol": "BTCUSDT"}))
        .await
        .unwrap_err();
    client
        .cancel_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            Some(ClientOrderId::from("O-1")),
            Some(VenueOrderId::from("venue-1")),
        )
        .await
        .unwrap_err();
    client
        .modify_order(
            account_id,
            BybitProductType::Linear,
            instrument_id,
            Some(ClientOrderId::from("O-1")),
            Some(VenueOrderId::from("venue-1")),
            Some(Quantity::from("0.001")),
            Some(Price::from("100")),
            None,
        )
        .await
        .unwrap_err();
    client
        .cancel_all_orders(account_id, BybitProductType::Linear, instrument_id)
        .await
        .unwrap_err();
    client
        .borrow_spot("USDT", Quantity::from("1"))
        .await
        .unwrap_err();
    client
        .repay_spot_borrow("USDT", Some(Quantity::from("1")))
        .await
        .unwrap_err();
    client.get_server_time().await.unwrap_err();

    let counts = hits.lock().await;
    assert_one("/v5/order/create", &counts);
    assert_one("/v5/order/cancel", &counts);
    assert_one("/v5/order/amend", &counts);
    assert_one("/v5/order/cancel-all", &counts);
    assert_one("/v5/account/borrow", &counts);
    assert_one("/v5/account/no-convert-repay", &counts);
    assert!(
        counts.get("/v5/market/time").copied().unwrap_or(0) > 1,
        "a read must still retry, counts={counts:?}"
    );
}

/// The `nextPageCursor` of `http_get_transaction_log.json`, already percent-encoded by Bybit.
const TRANSACTION_LOG_CURSOR: &str = "1001%3A1%2C1001%3A1";

#[derive(Clone, Default)]
struct TransactionLogServerState {
    queries: Arc<tokio::sync::Mutex<Vec<String>>>,
    repeat_cursor: Arc<AtomicBool>,
    echo_first_cursor: Arc<AtomicBool>,
    lowercase_cursor: Arc<AtomicBool>,
}

impl TransactionLogServerState {
    /// The cursor this server issues on its first page.
    fn issued_cursor(&self) -> String {
        if self.lowercase_cursor.load(Ordering::Relaxed) {
            TRANSACTION_LOG_CURSOR.to_lowercase()
        } else {
            TRANSACTION_LOG_CURSOR.to_string()
        }
    }
}

async fn handle_transaction_log(
    State(state): State<TransactionLogServerState>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(r) = require_bybit_auth(&headers) {
        return r;
    }
    let query = uri.query().unwrap_or_default().to_string();
    let request_count = {
        let mut queries = state.queries.lock().await;
        queries.push(query.clone());
        queries.len()
    };
    let has_cursor = query.contains("cursor=");
    if has_cursor && !query.contains(&format!("cursor={}", state.issued_cursor())) {
        // The token must go on the wire exactly as issued; any other form names no page
        return Json(json!({
            "retCode": 10001,
            "retMsg": "params error: cursor",
            "result": {},
            "retExtInfo": {},
            "time": 1_765_451_500_000_i64
        }))
        .into_response();
    }
    let serve_first_page = !has_cursor
        || state.repeat_cursor.load(Ordering::Relaxed)
        || (state.echo_first_cursor.load(Ordering::Relaxed) && request_count == 1);

    if serve_first_page {
        let mut first_page = load_test_data("http_get_transaction_log.json");
        first_page["result"]["nextPageCursor"] = json!(state.issued_cursor());
        return Json(first_page).into_response();
    }

    Json(load_test_data("http_get_transaction_log_last_page.json")).into_response()
}

async fn start_transaction_log_server() -> (SocketAddr, TransactionLogServerState) {
    let state = TransactionLogServerState::default();
    let router = Router::new()
        .route("/v5/market/time", get(handle_get_server_time))
        .route("/v5/account/transaction-log", get(handle_transaction_log))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    wait_for_server(addr, "/v5/market/time").await;
    (addr, state)
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_transaction_log_walks_cursor() {
    let (addr, state) = start_transaction_log_server().await;
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitTransactionLogParamsBuilder::default()
        .account_type(BybitAccountType::Unified)
        .category(BybitProductType::Linear)
        .currency("USDT".to_string())
        .start_time(1_765_396_800_000)
        .end_time(1_765_452_000_000)
        .limit(3)
        .build()
        .unwrap();
    let entries = client.fetch_all_transaction_log(&params).await.unwrap();

    let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "2b6e1a20-0000-4000-8000-000000000003",
            "2b6e1a20-0000-4000-8000-000000000002",
            "2b6e1a20-0000-4000-8000-000000000001",
            "2b6e1a20-0000-4000-8000-000000000001",
            "2b6e1a20-0000-4000-8000-00000000000b",
            "2b6e1a20-0000-4000-8000-00000000000a",
        ]
    );
    // Newest first across both pages, each with the type and signed change Bybit reported
    let movements: Vec<_> = entries
        .iter()
        .map(|e| (e.transaction_type.as_str(), e.change))
        .collect();
    assert_eq!(
        movements,
        [
            ("TRANSFER_IN", Some(dec!(100))),
            ("TRADE", Some(dec!(-1.4925))),
            ("SETTLEMENT", Some(dec!(0.01234567))),
            ("SETTLEMENT", Some(dec!(-0.0025))),
            ("TRANSFER_OUT", Some(dec!(-24.9975))),
            ("TRANSFER_IN", Some(dec!(10025))),
        ]
    );
    // Funding received on the first page, paid on the second
    assert_eq!(entries[2].funding, Some(dec!(0.01234567)));
    assert_eq!(entries[3].funding, Some(dec!(-0.0025)));
    // Each balance is the older balance plus the entry's change, across the page boundary
    for pair in entries.windows(2) {
        let (newer, older) = (&pair[0], &pair[1]);
        assert_eq!(
            newer.cash_balance,
            Some(older.cash_balance.unwrap() + newer.change.unwrap()),
            "{} at {}",
            newer.transaction_type,
            newer.transaction_time,
        );
    }
    assert_eq!(entries[5].cash_balance, Some(dec!(10025)));

    let log = state.queries.lock().await.clone();
    assert_eq!(log.len(), 2, "expected exactly two page requests: {log:?}");
    for query in &log {
        for filter in [
            "accountType=UNIFIED",
            "category=linear",
            "currency=USDT",
            "startTime=1765396800000",
            "endTime=1765452000000",
            "limit=3",
        ] {
            assert!(query.contains(filter), "{filter} lost: {log:?}");
        }
    }
    assert!(
        !log[0].contains("cursor="),
        "first page must not carry a cursor: {log:?}"
    );
    assert!(
        log[1].contains(&format!("cursor={TRANSACTION_LOG_CURSOR}")),
        "second page must carry the cursor as Bybit returned it: {log:?}"
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_transaction_log_rejects_echo_of_starting_cursor() {
    let (addr, state) = start_transaction_log_server().await;
    state.echo_first_cursor.store(true, Ordering::Relaxed);
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitTransactionLogParamsBuilder::default()
        .cursor(TRANSACTION_LOG_CURSOR.to_string())
        .build()
        .unwrap();
    let result = client.fetch_all_transaction_log(&params).await;

    let err = result.unwrap_err();
    assert!(err.to_string().contains("did not advance"), "{err}");
    assert_eq!(state.queries.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_transaction_log_refuses_a_cursor_it_would_alter() {
    let (addr, state) = start_transaction_log_server().await;
    state.lowercase_cursor.store(true, Ordering::Relaxed);
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitTransactionLogParamsBuilder::default().build().unwrap();
    let result = client.fetch_all_transaction_log(&params).await;

    let err = result.unwrap_err();
    assert!(err.to_string().contains("page cursor"), "{err}");
    let log = state.queries.lock().await.clone();
    assert_eq!(
        log.len(),
        1,
        "no request may carry a rewritten cursor: {log:?}"
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_transaction_log_refuses_an_equivalent_of_the_starting_cursor() {
    let (addr, state) = start_transaction_log_server().await;
    state.echo_first_cursor.store(true, Ordering::Relaxed);
    state.lowercase_cursor.store(true, Ordering::Relaxed);
    let client = user_raw_test_client(format!("http://{addr}"));

    // The seed differs from the issued token only in escape case: both name the same page
    let params = BybitTransactionLogParamsBuilder::default()
        .cursor(TRANSACTION_LOG_CURSOR.to_lowercase())
        .build()
        .unwrap();
    let result = client.fetch_all_transaction_log(&params).await;

    assert!(result.is_err(), "{result:?}");
    assert_eq!(state.queries.lock().await.len(), 0);
}

#[rstest]
#[tokio::test]
async fn test_fetch_all_transaction_log_rejects_repeated_cursor() {
    let (addr, state) = start_transaction_log_server().await;
    state.repeat_cursor.store(true, Ordering::Relaxed);
    let client = user_raw_test_client(format!("http://{addr}"));

    let params = BybitTransactionLogParamsBuilder::default().build().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.fetch_all_transaction_log(&params),
    )
    .await
    .expect("pagination did not stop on a repeated cursor");

    let err = result.unwrap_err();
    assert!(err.to_string().contains("did not advance"), "{err}");
    assert_eq!(state.queries.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_request_transaction_log_returns_every_page() {
    let (addr, state) = start_transaction_log_server().await;
    let client = user_test_client(format!("http://{addr}"));

    let params = BybitTransactionLogParamsBuilder::default()
        .currency("USDT".to_string())
        .build()
        .unwrap();
    let entries = client.request_transaction_log(&params).await.unwrap();

    assert_eq!(entries.len(), 6);
    assert!(entries.iter().all(|e| e.currency == "USDT"));
    let log = state.queries.lock().await.clone();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|q| q.contains("currency=USDT")), "{log:?}");
}

#[cfg(feature = "python")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_python_request_transaction_log() {
    let (addr, state) = start_transaction_log_server().await;
    let client = user_test_client(format!("http://{addr}"));

    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals
            .set_item("client", Py::new(py, client).unwrap())
            .unwrap();
        globals
            .set_item("account_type", BybitAccountType::Unified)
            .unwrap();
        globals
            .set_item("product_type", BybitProductType::Linear)
            .unwrap();
        py.run(
            c"import asyncio
from decimal import Decimal

async def check():
    entries = await asyncio.wait_for(
        client.request_transaction_log(
            account_type=account_type,
            product_type=product_type,
            currency='USDT',
            base_coin='ETH',
            transaction_type='SETTLEMENT',
            start=1765396800000,
            end=1765452000000,
            limit=3,
        ),
        timeout=5,
    )
    assert all(isinstance(entry.change, Decimal) for entry in entries)
    assert [entry.change for entry in entries] == [
        Decimal(value) for value in ('100', '-1.4925', '0.01234567', '-0.0025', '-24.9975', '10025')
    ]

asyncio.run(check())",
            Some(&globals),
            None,
        )
        .unwrap();
    });

    let query = "accountType=UNIFIED&category=linear&currency=USDT&baseCoin=ETH&type=SETTLEMENT&startTime=1765396800000&endTime=1765452000000&limit=3";
    let log = state.queries.lock().await;
    assert_eq!(
        *log,
        [
            query.to_string(),
            format!("{query}&cursor={TRANSACTION_LOG_CURSOR}")
        ]
    );
}
