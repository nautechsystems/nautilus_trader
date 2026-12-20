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

//! Integration tests for the Polymarket HTTP client using a mock server.

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderName, Method, StatusCode, Uri},
    response::{IntoResponse, Json, Response},
    routing::{delete, get, post},
};
use nautilus_common::{
    config::ConfigError, providers::InstrumentProvider, testing::wait_until_async,
};
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use nautilus_network::{http::HttpClient, retry::RetryConfig};
use nautilus_polymarket::{
    common::{
        credential::{Credential, EvmPrivateKey},
        enums::{PolymarketOrderType, PolymarketSignatureType, PolymarketTradeStatus},
    },
    config::{PolymarketInstrumentProviderConfig, PolymarketUpDownEventSlugConfig},
    filters::{
        EventParamsFilter, EventSlugFilter, GammaQueryFilter, InstrumentFilter, MarketSlugFilter,
        PredicateFilter, SearchFilter, TagFilter,
    },
    http::{
        auth::{create_api_key, derive_api_key},
        clob::{HeartbeatResponse, PolymarketClobHttpClient},
        data_api::PolymarketDataApiHttpClient,
        error::Error,
        gamma::{PolymarketGammaHttpClient, PolymarketGammaRawHttpClient},
        models::{PolymarketOrder, PolymarketTradeReport},
        query::{
            AssetType, CancelMarketOrdersParams, ClobVersionResponse, GetBalanceAllowanceParams,
            GetGammaEventsParams, GetGammaMarketsParams, GetOrdersParams, GetSearchParams,
            GetTradesParams,
        },
    },
    providers::{
        PolymarketInstrumentProvider, build_gamma_event_params_from_hashmap,
        build_gamma_params_from_hashmap,
    },
    signing::eip712::sign_clob_auth,
};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, from_str, json};
use ustr::Ustr;

// base64url of b"test_secret_key_32bytes_pad12345"
const TEST_API_SECRET_B64: &str = "dGVzdF9zZWNyZXRfa2V5XzMyYnl0ZXNfcGFkMTIzNDU=";
const TEST_ADDRESS: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";

type QueryPairs = Vec<(String, String)>;
type QueryPairLog = Arc<tokio::sync::Mutex<Vec<QueryPairs>>>;

#[derive(Clone)]
struct TestServerState {
    request_count: Arc<tokio::sync::Mutex<usize>>,
    last_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    last_headers: Arc<tokio::sync::Mutex<AHashMap<String, String>>>,
    last_method: Arc<tokio::sync::Mutex<Option<Method>>>,
    last_path: Arc<tokio::sync::Mutex<Option<String>>>,
    heartbeat_response_status: Arc<tokio::sync::Mutex<StatusCode>>,
    heartbeat_response: Arc<tokio::sync::Mutex<Value>>,
    version_response_status: Arc<tokio::sync::Mutex<StatusCode>>,
    version_response: Arc<tokio::sync::Mutex<Value>>,
    balance_response: Arc<tokio::sync::Mutex<Value>>,
    rate_limit_after: Arc<AtomicUsize>,
    rate_limit_response_headers: Arc<tokio::sync::Mutex<HeaderMap>>,
    get_orders_delay_secs: Arc<AtomicUsize>,
    orders_pages: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    orders_query_log: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    trades_pages: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    trades_query_log: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    gamma_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    gamma_markets_pages: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    gamma_markets_query_log: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    gamma_markets_query_pair_log: QueryPairLog,
    gamma_slug_responses: Arc<tokio::sync::Mutex<AHashMap<String, Value>>>,
    gamma_force_error: Arc<std::sync::atomic::AtomicBool>,
    gamma_error_response: Arc<tokio::sync::Mutex<Option<(StatusCode, Value)>>>,
    gamma_event_slug_responses: Arc<tokio::sync::Mutex<AHashMap<String, Value>>>,
    gamma_events_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    gamma_events_force_error: Arc<std::sync::atomic::AtomicBool>,
    gamma_events_pages: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    gamma_events_query_log: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    gamma_events_query_pair_log: QueryPairLog,
    gamma_tags_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    gamma_search_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    gamma_clob_token_responses: Arc<tokio::sync::Mutex<AHashMap<String, Value>>>,
    single_order_raw_response: Arc<tokio::sync::Mutex<Option<String>>>,
    single_order_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    data_api_position_pages: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    data_api_position_query_log: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    data_api_trade_pages: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    data_api_trade_raw_responses: Arc<tokio::sync::Mutex<VecDeque<String>>>,
    data_api_trade_query_log: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    data_api_error_response: Arc<tokio::sync::Mutex<Option<(StatusCode, Value)>>>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            request_count: Arc::new(tokio::sync::Mutex::new(0)),
            last_body: Arc::new(tokio::sync::Mutex::new(None)),
            last_headers: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            last_method: Arc::new(tokio::sync::Mutex::new(None)),
            last_path: Arc::new(tokio::sync::Mutex::new(None)),
            heartbeat_response_status: Arc::new(tokio::sync::Mutex::new(StatusCode::OK)),
            heartbeat_response: Arc::new(tokio::sync::Mutex::new(json!({
                "heartbeat_id": "heartbeat-next",
            }))),
            version_response_status: Arc::new(tokio::sync::Mutex::new(StatusCode::OK)),
            version_response: Arc::new(tokio::sync::Mutex::new(load_json(
                "http_version_response.json",
            ))),
            balance_response: Arc::new(tokio::sync::Mutex::new(load_json(
                "http_balance_allowance_collateral.json",
            ))),
            rate_limit_after: Arc::new(AtomicUsize::new(usize::MAX)),
            rate_limit_response_headers: Arc::new(tokio::sync::Mutex::new(HeaderMap::new())),
            get_orders_delay_secs: Arc::new(AtomicUsize::new(0)),
            orders_pages: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            orders_query_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            trades_pages: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            trades_query_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            gamma_response: Arc::new(tokio::sync::Mutex::new(None)),
            gamma_markets_pages: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            gamma_markets_query_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            gamma_markets_query_pair_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            gamma_slug_responses: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            gamma_force_error: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gamma_error_response: Arc::new(tokio::sync::Mutex::new(None)),
            gamma_event_slug_responses: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            gamma_events_response: Arc::new(tokio::sync::Mutex::new(None)),
            gamma_events_force_error: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gamma_events_pages: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            gamma_events_query_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            gamma_events_query_pair_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            gamma_tags_response: Arc::new(tokio::sync::Mutex::new(None)),
            gamma_search_response: Arc::new(tokio::sync::Mutex::new(None)),
            gamma_clob_token_responses: Arc::new(tokio::sync::Mutex::new(AHashMap::new())),
            single_order_raw_response: Arc::new(tokio::sync::Mutex::new(None)),
            single_order_response: Arc::new(tokio::sync::Mutex::new(None)),
            data_api_position_pages: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            data_api_position_query_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            data_api_trade_pages: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            data_api_trade_raw_responses: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            data_api_trade_query_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            data_api_error_response: Arc::new(tokio::sync::Mutex::new(None)),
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

fn test_credential() -> Credential {
    Credential::new(
        "test_api_key".into(),
        TEST_API_SECRET_B64.into(),
        "test_pass".into(),
    )
    .unwrap()
}

fn create_clob_client(addr: &SocketAddr) -> PolymarketClobHttpClient {
    create_clob_client_with_timeout(addr, 5)
}

fn create_clob_client_with_timeout(
    addr: &SocketAddr,
    timeout_secs: u64,
) -> PolymarketClobHttpClient {
    PolymarketClobHttpClient::new(
        test_credential(),
        TEST_ADDRESS.to_string(),
        Some(format!("http://{addr}")),
        timeout_secs,
    )
    .unwrap()
}

fn create_data_api_client(addr: &SocketAddr) -> PolymarketDataApiHttpClient {
    PolymarketDataApiHttpClient::new(Some(format!("http://{addr}")), 5).unwrap()
}

fn create_gamma_client(addr: &SocketAddr) -> PolymarketGammaRawHttpClient {
    PolymarketGammaRawHttpClient::new(Some(format!("http://{addr}")), 5).unwrap()
}

fn create_gamma_domain_client(addr: &SocketAddr) -> PolymarketGammaHttpClient {
    PolymarketGammaHttpClient::new(Some(format!("http://{addr}")), 5, RetryConfig::default())
        .unwrap()
}

fn gamma_market_with_slug(slug: &str, condition_id: &str, token_ids: [&str; 2]) -> Value {
    json!({
        "id": "100001",
        "conditionId": condition_id,
        "questionID": "0xquestion_test",
        "version": "v1",
        "clobTokenIds": format!("[\"{}\", \"{}\"]", token_ids[0], token_ids[1]),
        "outcomes": "[\"Yes\", \"No\"]",
        "outcomePrices": "[\"0.60\", \"0.40\"]",
        "question": format!("Test market for slug {slug}"),
        "description": "Test description",
        "startDate": "2025-01-01T00:00:00Z",
        "endDate": "2025-12-31T23:59:59Z",
        "active": true,
        "closed": false,
        "acceptingOrders": true,
        "enableOrderBook": true,
        "orderPriceMinTickSize": 0.01,
        "orderMinSize": 5.0,
        "makerBaseFee": 0,
        "takerBaseFee": 30,
        "slug": slug,
        "negRisk": false
    })
}

fn extract_headers(headers: &HeaderMap) -> AHashMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect()
}

async fn maybe_rate_limit(state: &TestServerState) -> Option<Response> {
    let mut count = state.request_count.lock().await;
    *count += 1;
    let limit = state.rate_limit_after.load(Ordering::Relaxed);
    if *count > limit {
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": "Rate limit exceeded"})),
        )
            .into_response();
        response
            .headers_mut()
            .extend(state.rate_limit_response_headers.lock().await.clone());
        Some(response)
    } else {
        None
    }
}

async fn handle_get_orders(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    let delay = state.get_orders_delay_secs.load(Ordering::Relaxed);
    if delay > 0 {
        tokio::time::sleep(Duration::from_secs(delay as u64)).await;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    state.orders_query_log.lock().await.push(params);
    let mut pages = state.orders_pages.lock().await;
    if let Some(page) = pages.pop_front() {
        return Json(page).into_response();
    }

    Json(load_json("http_open_orders_page.json")).into_response()
}

async fn handle_get_trades(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    state.trades_query_log.lock().await.push(params);
    let mut pages = state.trades_pages.lock().await;
    if let Some(page) = pages.pop_front() {
        return Json(page).into_response();
    }

    Json(load_json("http_trades_page.json")).into_response()
}

async fn handle_get_balance(State(state): State<TestServerState>, headers: HeaderMap) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    Json(state.balance_response.lock().await.clone()).into_response()
}

async fn handle_update_balance(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    *state.last_headers.lock().await = extract_headers(&headers);
    *state.last_path.lock().await = Some("/balance-allowance/update".to_string());

    if params.get("asset_type").map(String::as_str) == Some("COLLATERAL")
        && params.get("signature_type").map(String::as_str) == Some("0")
    {
        StatusCode::OK.into_response()
    } else {
        StatusCode::BAD_REQUEST.into_response()
    }
}

async fn handle_post_order(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        *state.last_body.lock().await = Some(v);
    }

    Json(load_json("http_order_response_ok.json")).into_response()
}

async fn handle_post_orders(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);

    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let response_count = value.as_array().map_or(0, Vec::len);
    *state.last_body.lock().await = Some(value);
    Json(Value::Array(vec![
        load_json("http_order_response_ok.json");
        response_count
    ]))
    .into_response()
}

async fn handle_delete_order(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        *state.last_body.lock().await = Some(v);
    }

    Json(load_json("http_cancel_response_ok.json")).into_response()
}

async fn handle_delete_orders(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        *state.last_body.lock().await = Some(v);
    }

    Json(load_json("http_batch_cancel_response.json")).into_response()
}

async fn handle_cancel_all(State(state): State<TestServerState>, headers: HeaderMap) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    *state.last_body.lock().await = None;
    Json(load_json("http_batch_cancel_response.json")).into_response()
}

async fn handle_cancel_market(
    State(state): State<TestServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    *state.last_headers.lock().await = extract_headers(&headers);
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        *state.last_body.lock().await = Some(v);
    }

    Json(load_json("http_batch_cancel_response.json")).into_response()
}

async fn handle_heartbeat(
    State(state): State<TestServerState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    *state.last_headers.lock().await = extract_headers(&headers);
    *state.last_method.lock().await = Some(Method::POST);
    *state.last_path.lock().await = Some(uri.path().to_string());
    if let Ok(value) = serde_json::from_slice::<Value>(&body) {
        *state.last_body.lock().await = Some(value);
    }

    let status = *state.heartbeat_response_status.lock().await;
    let response = state.heartbeat_response.lock().await.clone();
    let mut response = (status, Json(response)).into_response();
    response
        .headers_mut()
        .extend(state.rate_limit_response_headers.lock().await.clone());
    response
}

async fn handle_gamma_markets(
    State(state): State<TestServerState>,
    uri: Uri,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some((status, body)) = state.gamma_error_response.lock().await.clone() {
        return (status, Json(body)).into_response();
    }

    if state
        .gamma_force_error
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    state
        .gamma_markets_query_log
        .lock()
        .await
        .push(params.clone());
    state
        .gamma_markets_query_pair_log
        .lock()
        .await
        .push(query_pairs(&uri));

    if let Some(slug) = params.get("slug") {
        let slug_map = state.gamma_slug_responses.lock().await;
        if let Some(v) = slug_map.get(slug) {
            return Json(v.clone()).into_response();
        }
    }

    // Check for clob_token_ids-based lookup
    if let Some(resp) = handle_gamma_markets_with_clob_tokens(&state, &params).await {
        return resp;
    }

    // Paginated queue takes precedence so tests can simulate multi-page responses
    if let Some(page) = state.gamma_markets_pages.lock().await.pop_front() {
        return Json(page).into_response();
    }

    let resp = state.gamma_response.lock().await;
    match resp.as_ref() {
        Some(v) => Json(v.clone()).into_response(),
        None => Json(json!([])).into_response(),
    }
}

async fn handle_gamma_markets_keyset(
    State(state): State<TestServerState>,
    uri: Uri,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    state.gamma_markets_query_log.lock().await.push(params);
    state
        .gamma_markets_query_pair_log
        .lock()
        .await
        .push(query_pairs(&uri));
    if uri.to_string().len() > 8192 {
        return StatusCode::URI_TOO_LONG.into_response();
    }

    if let Some(page) = state.gamma_markets_pages.lock().await.pop_front() {
        return Json(page).into_response();
    }

    let response = state
        .gamma_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| json!([]));
    Json(json!({"markets": response})).into_response()
}

fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    uri.query().map_or_default(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect()
    })
}

async fn handle_gamma_markets_with_clob_tokens(
    state: &TestServerState,
    params: &HashMap<String, String>,
) -> Option<Response> {
    if let Some(clob_ids) = params.get("clob_token_ids") {
        let map = state.gamma_clob_token_responses.lock().await;
        if let Some(v) = map.get(clob_ids) {
            return Some(Json(v.clone()).into_response());
        }

        // If specific clob_token_ids are requested but not in the map,
        // check all registered slug responses for matching token_ids
        return None;
    }

    None
}

async fn handle_gamma_events(
    State(state): State<TestServerState>,
    uri: Uri,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    state
        .gamma_events_query_pair_log
        .lock()
        .await
        .push(query_pairs(&uri));

    if state
        .gamma_events_force_error
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    if let Some(slug) = params.get("slug") {
        let slug_map = state.gamma_event_slug_responses.lock().await;
        if let Some(v) = slug_map.get(slug) {
            return Json(v.clone()).into_response();
        }
    }

    // Return generic events response if set
    let resp = state.gamma_events_response.lock().await;
    if let Some(v) = resp.as_ref() {
        return Json(v.clone()).into_response();
    }

    Json(json!([])).into_response()
}

async fn handle_gamma_events_keyset(
    State(state): State<TestServerState>,
    uri: Uri,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    state.gamma_events_query_log.lock().await.push(params);
    state
        .gamma_events_query_pair_log
        .lock()
        .await
        .push(query_pairs(&uri));

    if state
        .gamma_events_force_error
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    if let Some(page) = state.gamma_events_pages.lock().await.pop_front() {
        return Json(page).into_response();
    }

    let events = state
        .gamma_events_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| json!([]));
    Json(json!({"events": events})).into_response()
}

async fn handle_gamma_tags(State(state): State<TestServerState>) -> Response {
    let resp = state.gamma_tags_response.lock().await;
    match resp.as_ref() {
        Some(v) => Json(v.clone()).into_response(),
        None => Json(json!([])).into_response(),
    }
}

async fn handle_public_search(State(state): State<TestServerState>) -> Response {
    let resp = state.gamma_search_response.lock().await;
    match resp.as_ref() {
        Some(v) => Json(v.clone()).into_response(),
        None => Json(json!({"markets": [], "events": []})).into_response(),
    }
}

async fn handle_data_api_trades(
    State(state): State<TestServerState>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some((status, body)) = state.data_api_error_response.lock().await.clone() {
        return (status, Json(body)).into_response();
    }

    state
        .data_api_trade_query_log
        .lock()
        .await
        .push(params.clone());

    if let Some(body) = state.data_api_trade_raw_responses.lock().await.pop_front() {
        return ([("content-type", "application/json")], body).into_response();
    }

    // The v2 condition feed ignores start/end bounds, so pages are served
    // verbatim from the queue and window filtering happens client-side.
    let all_trades = state.data_api_trade_pages.lock().await;
    let page_index: usize = params
        .get("cursor")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    let data = all_trades
        .get(page_index)
        .cloned()
        .unwrap_or_else(|| json!([]));
    Json(data_api_page(&data, page_index, all_trades.len())).into_response()
}

async fn handle_data_api_positions(
    State(state): State<TestServerState>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = maybe_rate_limit(&state).await {
        return r;
    }

    if let Some((status, body)) = state.data_api_error_response.lock().await.clone() {
        return (status, Json(body)).into_response();
    }

    state
        .data_api_position_query_log
        .lock()
        .await
        .push(params.clone());
    let pages = state.data_api_position_pages.lock().await;
    let page_index: usize = params
        .get("cursor")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    let data = pages.get(page_index).cloned().unwrap_or_else(|| json!([]));
    Json(data_api_page(&data, page_index, pages.len())).into_response()
}

async fn handle_get_order(State(state): State<TestServerState>) -> Response {
    if let Some(response) = state.single_order_raw_response.lock().await.clone() {
        return (StatusCode::OK, response).into_response();
    }

    let resp = state.single_order_response.lock().await;
    match resp.as_ref() {
        Some(v) => Json(v.clone()).into_response(),
        // Simulate empty 200 OK (no body)
        None => (StatusCode::OK, "").into_response(),
    }
}

async fn handle_get_version(State(state): State<TestServerState>, headers: HeaderMap) -> Response {
    *state.last_method.lock().await = Some(Method::GET);
    *state.last_path.lock().await = Some("/version".to_string());
    *state.last_headers.lock().await = extract_headers(&headers);
    let status = *state.version_response_status.lock().await;
    let response = state.version_response.lock().await.clone();
    (status, Json(response)).into_response()
}

async fn handle_health() -> impl IntoResponse {
    StatusCode::OK
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/data/orders", get(handle_get_orders))
        .route("/data/order/{id}", get(handle_get_order))
        .route("/data/trades", get(handle_get_trades))
        .route("/version", get(handle_get_version))
        .route("/balance-allowance", get(handle_get_balance))
        .route("/balance-allowance/update", get(handle_update_balance))
        .route(
            "/order",
            post(handle_post_order).delete(handle_delete_order),
        )
        .route(
            "/orders",
            post(handle_post_orders).delete(handle_delete_orders),
        )
        .route("/cancel-all", delete(handle_cancel_all))
        .route("/cancel-market-orders", delete(handle_cancel_market))
        .route("/v1/heartbeats", post(handle_heartbeat))
        .route("/markets", get(handle_gamma_markets))
        .route("/markets/keyset", get(handle_gamma_markets_keyset))
        .route("/events", get(handle_gamma_events))
        .route("/events/keyset", get(handle_gamma_events_keyset))
        .route("/tags", get(handle_gamma_tags))
        .route("/public-search", get(handle_public_search))
        .route("/v2/positions", get(handle_data_api_positions))
        .route("/v2/trades", get(handle_data_api_trades))
        .route("/health", get(handle_health))
        .with_state(state)
}

async fn start_mock_server(state: TestServerState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_test_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    wait_until_async(
        || async move {
            HttpClient::builder()
                .build()
                .unwrap()
                .get(format!("http://{addr}/health"), None, None, Some(1), None)
                .await
                .is_ok()
        },
        Duration::from_secs(5),
    )
    .await;

    addr
}

#[rstest]
#[tokio::test]
async fn test_get_orders_returns_orders() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let orders = client.get_orders(GetOrdersParams::default()).await.unwrap();

    assert_eq!(orders.len(), 2);
    assert_eq!(
        orders[0].id,
        "0xaaaa000000000000000000000000000000000000000000000000000000000001"
    );
    assert_eq!(
        orders[1].id,
        "0xbbbb000000000000000000000000000000000000000000000000000000000002"
    );
}

#[rstest]
#[tokio::test]
async fn test_get_version_returns_typed_response() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let response = client.get_version().await.unwrap();

    assert_eq!(response, ClobVersionResponse { version: 2 });
    assert_eq!(*state.last_method.lock().await, Some(Method::GET));
    assert_eq!(state.last_path.lock().await.as_deref(), Some("/version"));
    assert!(!state.last_headers.lock().await.contains_key("poly_address"));
}

#[rstest]
#[tokio::test]
async fn test_get_version_rejects_invalid_response_shape() {
    let state = TestServerState::default();
    *state.version_response.lock().await = json!({"version": "2"});
    let addr = start_mock_server(state).await;
    let client = create_clob_client(&addr);

    let error = client.get_version().await.unwrap_err();

    assert!(matches!(error, Error::Serde(_)));
}

#[rstest]
#[tokio::test]
async fn test_get_version_preserves_http_error() {
    let state = TestServerState::default();
    *state.version_response_status.lock().await = StatusCode::SERVICE_UNAVAILABLE;
    *state.version_response.lock().await = json!({"error": "version unavailable"});
    let addr = start_mock_server(state).await;
    let client = create_clob_client(&addr);

    let error = client.get_version().await.unwrap_err();

    assert!(matches!(
        error,
        Error::Http {
            status: 503,
            ref message,
            ..
        } if message == "version unavailable"
    ));
}

#[rstest]
#[tokio::test]
async fn test_get_trades_returns_trades() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let trades = client.get_trades(GetTradesParams::default()).await.unwrap();

    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].id, "trade-0x001");
}

#[rstest]
#[case::failed(PolymarketTradeStatus::Failed)]
#[case::not_broadcast(PolymarketTradeStatus::MatchedNotBroadcasted)]
#[tokio::test]
async fn test_get_trades_preserves_mixed_pages_without_transaction_hashes(
    #[case] status: PolymarketTradeStatus,
    #[values(None, Some(Value::Null), Some(json!("")))] hash: Option<Value>,
) {
    let state = TestServerState::default();
    let mut first = load_json("http_trades_page.json");
    let confirmed: PolymarketTradeReport =
        serde_json::from_value(first["data"][0].clone()).unwrap();
    let mut hashless = first["data"][0].clone();
    hashless["id"] = json!("trade-hashless");
    hashless["status"] = json!(status);
    hashless.as_object_mut().unwrap().remove("transaction_hash");
    if let Some(hash) = hash {
        hashless["transaction_hash"] = hash;
    }

    first["data"].as_array_mut().unwrap().push(hashless);
    first["next_cursor"] = json!("page-2");
    let mut second = load_json("http_trades_page.json");
    second["data"][0]["id"] = json!("trade-0x002");
    state.trades_pages.lock().await.extend([first, second]);
    let mut expected_hashless = confirmed.clone();
    expected_hashless.id = "trade-hashless".to_string();
    expected_hashless.status = status;
    expected_hashless.transaction_hash = None;
    let mut expected_second = confirmed.clone();
    expected_second.id = "trade-0x002".to_string();

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);
    let trades = client.get_trades(GetTradesParams::default()).await.unwrap();
    let queries = state.trades_query_log.lock().await;
    let cursors: Vec<_> = queries
        .iter()
        .map(|query| query.get("next_cursor").map(String::as_str))
        .collect();

    assert_eq!(trades, vec![confirmed, expected_hashless, expected_second]);
    assert_eq!(cursors, vec![Some("MA=="), Some("page-2")]);
}

#[rstest]
#[case(301)]
#[case(302)]
#[case(303)]
#[case(307)]
#[case(308)]
#[tokio::test]
async fn test_authenticated_requests_reject_redirects(
    #[case] status: u16,
    #[values("trades", "heartbeat", "create", "derive")] operation: &str,
) {
    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = destination.local_addr().unwrap();
    let destination_requests = Arc::new(AtomicUsize::new(0));
    let requests = destination_requests.clone();
    let destination_router = Router::new().fallback(move || {
        let requests = requests.clone();
        async move {
            requests.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    });

    let destination_task = tokio::spawn(async move {
        axum::serve(destination, destination_router).await.unwrap();
    });

    let redirect_status = Arc::new(AtomicUsize::new(200));
    let response_status = redirect_status.clone();
    let origin_requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let requests = origin_requests.clone();
    let origin_router = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
        let requests = requests.clone();
        let response_status = response_status.clone();

        async move {
            let response_body = match uri.path() {
                "/data/trades" => json!({"data": [], "next_cursor": "LTE="}),
                "/v1/heartbeats" => json!({"heartbeat_id": "next-heartbeat"}),
                "/auth/api-key" | "/auth/derive-api-key" => json!({
                    "apiKey": "new-api-key", "secret": TEST_API_SECRET_B64, "passphrase": "new-passphrase",
                }),
                path => panic!("Unexpected request path: {path}"),
            };

            requests.lock().await.push((method, uri, headers, body));
            let status = StatusCode::from_u16(response_status.load(Ordering::SeqCst) as u16).unwrap();
            if status.is_redirection() {
                (status, [("location", format!("http://{target}/redirected"))], "redirect refused").into_response()
            } else {
                Json(response_body).into_response()
            }
        }
    });

    let origin_task = tokio::spawn(async move {
        axum::serve(origin, origin_router).await.unwrap();
    });

    let client = create_clob_client(&addr);
    let private_key =
        EvmPrivateKey::new("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .unwrap();
    let base_url = format!("http://{addr}");

    for expected_status in [200, status] {
        redirect_status.store(usize::from(expected_status), Ordering::SeqCst);

        let result = match operation {
            "trades" => client
                .get_trades(GetTradesParams::default())
                .await
                .map(|trades| {
                    assert_eq!(trades.len(), 0);
                }),
            "heartbeat" => client
                .post_heartbeat("previous-heartbeat")
                .await
                .map(|heartbeat| {
                    assert_eq!(
                        heartbeat,
                        HeartbeatResponse::Acknowledged("next-heartbeat".into())
                    );
                }),
            "create" | "derive" => {
                let result = if operation == "create" {
                    create_api_key(&private_key, 7, Some(&base_url)).await
                } else {
                    derive_api_key(&private_key, 7, Some(&base_url)).await
                };

                result.map(|credentials| {
                    assert_eq!(credentials.api_key.expose_secret(), "new-api-key");
                    assert_eq!(credentials.secret.expose_secret(), TEST_API_SECRET_B64);
                    assert_eq!(credentials.passphrase.expose_secret(), "new-passphrase");
                })
            }
            _ => unreachable!(),
        };

        assert_eq!(destination_requests.load(Ordering::SeqCst), 0);

        if expected_status == 200 {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(Error::Http { status: actual, message, .. }) if actual == status && message == "redirect refused")
            );
        }
    }

    origin_task.abort();
    destination_task.abort();

    let requests = origin_requests.lock().await;
    assert_eq!(requests.len(), 2);

    let (expected_method, expected_path) = match operation {
        "trades" => (Method::GET, "/data/trades"),
        "heartbeat" => (Method::POST, "/v1/heartbeats"),
        "create" => (Method::POST, "/auth/api-key"),
        "derive" => (Method::GET, "/auth/derive-api-key"),
        _ => unreachable!(),
    };

    for (method, uri, headers, body) in requests.iter() {
        assert_eq!(*method, expected_method);
        assert_eq!(uri.path(), expected_path);

        if operation == "heartbeat" {
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap(),
                json!({"heartbeat_id": "previous-heartbeat"})
            );
        } else {
            assert_eq!(body.len(), 0);
        }

        let timestamp = headers["poly_timestamp"].to_str().unwrap();

        if matches!(operation, "trades" | "heartbeat") {
            assert_eq!(headers["poly_api_key"], "test_api_key");
            assert_eq!(headers["poly_passphrase"], "test_pass");
            assert_eq!(headers["poly_address"], TEST_ADDRESS);
            assert_eq!(
                headers["poly_signature"],
                test_credential().sign(
                    timestamp,
                    method.as_str(),
                    uri.path(),
                    std::str::from_utf8(body).unwrap(),
                )
            );
        } else {
            let (address, signature) = sign_clob_auth(&private_key, timestamp, 7).unwrap();
            assert_eq!(headers["poly_address"], address);
            assert_eq!(headers["poly_signature"], signature);
            assert_eq!(headers["poly_nonce"], "7");
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_get_trades_paginates_with_returned_cursor() {
    let state = TestServerState::default();
    let mut first = load_json("http_trades_page.json");
    first["next_cursor"] = json!("page-2");
    let mut second = load_json("http_trades_page.json");
    second["data"][0]["id"] = json!("trade-0x002");
    second["next_cursor"] = json!("LTE=");
    state.trades_pages.lock().await.extend([first, second]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let trades = client.get_trades(GetTradesParams::default()).await.unwrap();
    let queries = state.trades_query_log.lock().await;

    assert_eq!(trades.len(), 2);
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries[0].get("next_cursor").map(String::as_str),
        Some("MA==")
    );
    assert_eq!(
        queries[1].get("next_cursor").map(String::as_str),
        Some("page-2")
    );
}

#[rstest]
#[tokio::test]
async fn test_get_balance_allowance_returns_data() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let balance = client
        .get_balance_allowance(GetBalanceAllowanceParams::default())
        .await
        .unwrap();

    assert_eq!(balance.balance, rust_decimal_macros::dec!(37_506_152));
    assert!(balance.allowance.is_none());
    assert_eq!(balance.allowances.len(), 3);
    assert!(balance.allowances.values().all(|value| {
        value == "115792089237316195423570985008687907853269984665640564039457584007913129639935"
    }));
}

#[rstest]
#[tokio::test]
async fn test_get_balance_allowance_rejects_malformed_spender() {
    let state = TestServerState::default();
    *state.balance_response.lock().await = json!({
        "balance": "37506152",
        "allowances": {"exchange": "1000"},
    });
    let addr = start_mock_server(state).await;
    let client = create_clob_client(&addr);
    let error = client
        .get_balance_allowance(GetBalanceAllowanceParams::default())
        .await
        .expect_err("strict allowance evidence must reject the malformed spender");

    assert!(error.to_string().contains("invalid spender"));
}

#[rstest]
#[tokio::test]
async fn test_update_balance_allowance_accepts_empty_response() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    client
        .update_balance_allowance(GetBalanceAllowanceParams {
            asset_type: Some(AssetType::Collateral),
            signature_type: Some(PolymarketSignatureType::Eoa),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(
        state.last_path.lock().await.as_deref(),
        Some("/balance-allowance/update")
    );
    assert!(
        state
            .last_headers
            .lock()
            .await
            .contains_key("poly_signature")
    );
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_sends_order_id_in_body() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);
    let order_id = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";

    client.cancel_order(order_id).await.unwrap();

    let body = state.last_body.lock().await;
    let body = body.as_ref().unwrap();
    assert_eq!(body.get("orderID").unwrap().as_str().unwrap(), order_id);
}

#[rstest]
#[tokio::test]
async fn test_cancel_orders_sends_ids_array() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);
    let id1 = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let id2 = "0x2222222222222222222222222222222222222222222222222222222222222222";

    client.cancel_orders(&[id1, id2]).await.unwrap();

    let body = state.last_body.lock().await;
    let ids = body.as_ref().unwrap().as_array().unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0].as_str().unwrap(), id1);
    assert_eq!(ids[1].as_str().unwrap(), id2);
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_sends_no_body() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    client.cancel_all().await.unwrap();

    // Server clears last_body to None for cancel-all (no body expected)
    let body = state.last_body.lock().await;
    assert!(body.is_none());
}

#[rstest]
#[tokio::test]
async fn test_cancel_market_orders_sends_market_param() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);
    let market = "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917";

    let params = CancelMarketOrdersParams {
        market: Some(market.to_string()),
        asset_id: None,
    };

    client.cancel_market_orders(params).await.unwrap();

    let body = state.last_body.lock().await;
    assert_eq!(
        body.as_ref()
            .unwrap()
            .get("market")
            .unwrap()
            .as_str()
            .unwrap(),
        market
    );
}

#[rstest]
#[tokio::test]
async fn test_cancel_market_orders_sends_asset_id_without_market() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);
    let asset_id = "71321045679252212594626385532706912750332728571942532289631379312455583992563";

    let params = CancelMarketOrdersParams {
        market: None,
        asset_id: Some(asset_id.to_string()),
    };

    client.cancel_market_orders(params).await.unwrap();

    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({"asset_id": asset_id}))
    );
}

#[rstest]
#[tokio::test]
async fn test_authenticated_requests_include_poly_headers() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    client.get_orders(GetOrdersParams::default()).await.unwrap();

    let headers = state.last_headers.lock().await;
    assert!(
        headers.contains_key("poly_address"),
        "Missing POLY_ADDRESS header"
    );
    assert!(
        headers.contains_key("poly_signature"),
        "Missing POLY_SIGNATURE header"
    );
    assert!(
        headers.contains_key("poly_timestamp"),
        "Missing POLY_TIMESTAMP header"
    );
    assert!(
        headers.contains_key("poly_api_key"),
        "Missing POLY_API_KEY header"
    );
    assert!(
        headers.contains_key("poly_passphrase"),
        "Missing POLY_PASSPHRASE header"
    );
    assert_eq!(headers["poly_address"], TEST_ADDRESS);
    assert_eq!(headers["poly_api_key"], "test_api_key");
    assert_eq!(headers["poly_passphrase"], "test_pass");
}

#[rstest]
#[tokio::test]
async fn test_post_heartbeat_sends_chained_body_and_l2_headers() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let response = client.post_heartbeat("heartbeat-current").await.unwrap();

    let headers = state.last_headers.lock().await;
    let timestamp = &headers["poly_timestamp"];
    let body = serde_json::to_string(&json!({
        "heartbeat_id": "heartbeat-current",
    }))
    .unwrap();
    let expected_signature = test_credential().sign(timestamp, "POST", "/v1/heartbeats", &body);

    assert_eq!(
        response,
        HeartbeatResponse::Acknowledged("heartbeat-next".to_string())
    );
    assert_eq!(*state.last_method.lock().await, Some(Method::POST));
    assert_eq!(
        state.last_path.lock().await.as_deref(),
        Some("/v1/heartbeats")
    );
    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({
            "heartbeat_id": "heartbeat-current",
        }))
    );
    assert_eq!(headers["poly_address"], TEST_ADDRESS);
    assert_eq!(headers["poly_api_key"], "test_api_key");
    assert_eq!(headers["poly_passphrase"], "test_pass");
    assert_eq!(headers["poly_signature"], expected_signature);
}

// The `status_ok` case is the legacy `/heartbeats` shape, which carries no ID to chain,
// so accepting it would silently mask a wrong route.
#[rstest]
#[case::status_ok(json!({"status": "ok"}))]
#[case::unknown_status(json!({"status": "rejected"}))]
#[case::empty_id(json!({"heartbeat_id": ""}))]
#[tokio::test]
async fn test_post_heartbeat_rejects_success_without_id(#[case] response_body: Value) {
    let state = TestServerState::default();
    *state.heartbeat_response.lock().await = response_body;
    let addr = start_mock_server(state).await;
    let client = create_clob_client(&addr);

    let error = client.post_heartbeat("").await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "exchange error: Heartbeat acknowledgment was invalid"
    );
}

#[rstest]
#[tokio::test]
async fn test_post_heartbeat_returns_replacement_id_from_bad_request() {
    let state = TestServerState::default();
    *state.heartbeat_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.heartbeat_response.lock().await = json!({
        "heartbeat_id": "heartbeat-current",
        "error_msg": "Invalid Heartbeat ID",
    });
    let addr = start_mock_server(state).await;
    let client = create_clob_client(&addr);

    let response = client.post_heartbeat("heartbeat-expired").await.unwrap();

    assert_eq!(
        response,
        HeartbeatResponse::Resynchronize("heartbeat-current".to_string())
    );
}

#[rstest]
#[tokio::test]
async fn test_post_heartbeat_rate_limit_preserves_retry_after() {
    let state = TestServerState::default();
    *state.heartbeat_response_status.lock().await = StatusCode::TOO_MANY_REQUESTS;
    *state.heartbeat_response.lock().await = json!({"error": "Too Many Requests"});

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        HeaderName::from_static("retry-after"),
        "1.2500001".parse().unwrap(),
    );
    *state.rate_limit_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state).await;
    let client = create_clob_client(&addr);

    let error = client
        .post_heartbeat("heartbeat-current")
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::RateLimit {
            endpoint: "/v1/heartbeats",
            token_cost: 0,
            retry_after_ms: Some(1_251),
            message,
            ..
        } if message == "Too Many Requests"
    ));
}

#[rstest]
#[tokio::test]
async fn test_rate_limit_returns_error() {
    let state = TestServerState::default();
    state.rate_limit_after.store(2, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    assert!(client.get_orders(GetOrdersParams::default()).await.is_ok());
    assert!(client.get_orders(GetOrdersParams::default()).await.is_ok());

    // Third request exceeds the limit
    let result = client.get_orders(GetOrdersParams::default()).await;
    assert!(result.is_err());
}

#[rstest]
#[tokio::test]
async fn test_order_rate_limit_preserves_retry_after_and_is_definitive() {
    let state = TestServerState::default();
    state.rate_limit_after.store(0, Ordering::Relaxed);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        HeaderName::from_static("poly-ratelimit-remaining"),
        "0".parse().unwrap(),
    );
    response_headers.insert(
        HeaderName::from_static("poly-ratelimit-tier"),
        "Standard".parse().unwrap(),
    );
    response_headers.insert(HeaderName::from_static("retry-after"), "2".parse().unwrap());
    *state.rate_limit_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state).await;
    let client = PolymarketClobHttpClient::new(
        test_credential(),
        "0x0000000000000000000000000000000000000248".to_string(),
        Some(format!("http://{addr}")),
        5,
    )
    .unwrap();
    let order: PolymarketOrder =
        serde_json::from_value(load_json("http_signed_order.json")).unwrap();

    let error = client
        .post_order(&order, PolymarketOrderType::GTC, false)
        .await
        .unwrap_err();

    let Error::RateLimit {
        endpoint,
        token_cost,
        retry_after_ms,
        message,
        signer_limited,
    } = &error
    else {
        panic!("expected rate-limit error, was {error}");
    };

    assert_eq!(*endpoint, "/order");
    assert_eq!(*token_cost, 1);
    assert_eq!(*retry_after_ms, Some(2_000));
    assert_eq!(message, "Rate limit exceeded");
    assert!(signer_limited);
    assert_eq!(error.strategy_reason(), "Rate limit exceeded");
    assert!(error.is_retryable());
    assert!(!error.is_submit_outcome_unknown());
}

#[rstest]
#[tokio::test]
async fn test_order_rate_limit_without_signer_headers_is_unknown() {
    let state = TestServerState::default();
    state.rate_limit_after.store(0, Ordering::Relaxed);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "2".parse().unwrap());
    *state.rate_limit_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state).await;
    let client = PolymarketClobHttpClient::new(
        test_credential(),
        "0x0000000000000000000000000000000000000252".to_string(),
        Some(format!("http://{addr}")),
        5,
    )
    .unwrap();
    let order: PolymarketOrder =
        serde_json::from_value(load_json("http_signed_order.json")).unwrap();

    let error = client
        .post_order(&order, PolymarketOrderType::GTC, false)
        .await
        .unwrap_err();

    let Error::RateLimit {
        endpoint,
        token_cost,
        retry_after_ms,
        message,
        signer_limited,
    } = &error
    else {
        panic!("expected rate-limit error, was {error}");
    };

    assert_eq!(*endpoint, "/order");
    assert_eq!(*token_cost, 1);
    assert_eq!(*retry_after_ms, Some(2_000));
    assert_eq!(message, "Rate limit exceeded");
    assert!(!signer_limited);
    assert!(error.is_retryable());
    assert!(error.is_submit_outcome_unknown());
}

#[rstest]
#[tokio::test]
async fn test_batch_order_rate_limit_reports_entry_cost() {
    let state = TestServerState::default();
    state.rate_limit_after.store(0, Ordering::Relaxed);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "1".parse().unwrap());
    *state.rate_limit_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state).await;
    let client = PolymarketClobHttpClient::new(
        test_credential(),
        "0x0000000000000000000000000000000000000249".to_string(),
        Some(format!("http://{addr}")),
        5,
    )
    .unwrap();
    let order: PolymarketOrder =
        serde_json::from_value(load_json("http_signed_order.json")).unwrap();

    let orders = [
        (&order, PolymarketOrderType::GTC, false),
        (&order, PolymarketOrderType::GTC, false),
        (&order, PolymarketOrderType::GTC, false),
    ];

    let error = client.post_orders(&orders).await.unwrap_err();

    let Error::RateLimit {
        endpoint,
        token_cost,
        retry_after_ms,
        message,
        ..
    } = error
    else {
        panic!("expected rate-limit error");
    };

    assert_eq!(endpoint, "/orders");
    assert_eq!(token_cost, 3);
    assert_eq!(retry_after_ms, Some(1_000));
    assert_eq!(message, "Rate limit exceeded");
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_rate_limit_reports_submitted_id_cost() {
    let state = TestServerState::default();
    state.rate_limit_after.store(0, Ordering::Relaxed);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "1".parse().unwrap());
    *state.rate_limit_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state).await;
    let client = PolymarketClobHttpClient::new(
        test_credential(),
        "0x0000000000000000000000000000000000000250".to_string(),
        Some(format!("http://{addr}")),
        5,
    )
    .unwrap();

    let error = client
        .cancel_orders(&["order-1", "order-2"])
        .await
        .unwrap_err();

    let Error::RateLimit {
        endpoint,
        token_cost,
        retry_after_ms,
        message,
        ..
    } = error
    else {
        panic!("expected rate-limit error");
    };

    assert_eq!(endpoint, "/orders");
    assert_eq!(token_cost, 2);
    assert_eq!(retry_after_ms, Some(1_000));
    assert_eq!(message, "Rate limit exceeded");
}

#[rstest]
#[tokio::test]
async fn test_retry_after_delays_next_order_request() {
    let state = TestServerState::default();
    state.rate_limit_after.store(0, Ordering::Relaxed);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "2".parse().unwrap());
    *state.rate_limit_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state.clone()).await;
    let client = PolymarketClobHttpClient::new(
        test_credential(),
        "0x0000000000000000000000000000000000000251".to_string(),
        Some(format!("http://{addr}")),
        5,
    )
    .unwrap();
    let order: PolymarketOrder =
        serde_json::from_value(load_json("http_signed_order.json")).unwrap();

    let error = client
        .post_order(&order, PolymarketOrderType::GTC, false)
        .await
        .unwrap_err();
    tokio::time::pause();

    assert!(matches!(
        error,
        Error::RateLimit {
            endpoint: "/order",
            token_cost: 1,
            retry_after_ms: Some(2_000),
            message,
            ..
        } if message == "Rate limit exceeded"
    ));
    state.rate_limit_after.store(usize::MAX, Ordering::Relaxed);

    let retry_client = client.clone();
    let retry_order = order.clone();

    let retry = tokio::spawn(async move {
        retry_client
            .post_order(&retry_order, PolymarketOrderType::GTC, false)
            .await
    });

    tokio::task::yield_now().await;
    assert_eq!(*state.request_count.lock().await, 1);

    tokio::time::advance(Duration::from_millis(1_900)).await;
    assert_eq!(*state.request_count.lock().await, 1);

    tokio::time::resume();
    retry.await.unwrap().unwrap();
    assert_eq!(*state.request_count.lock().await, 2);
}

#[rstest]
#[tokio::test]
async fn test_request_times_out_when_server_is_slow() {
    // Server stalls for 3s; client is configured with a 1s transport timeout.
    // The request must error with a timeout near the 1s mark, not earlier
    // (would mean a different error class) and not later (would mean the
    // timeout did not engage).
    let state = TestServerState::default();
    state.get_orders_delay_secs.store(3, Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client_with_timeout(&addr, 1);

    let started = std::time::Instant::now();
    let result = client.get_orders(GetOrdersParams::default()).await;
    let elapsed = started.elapsed();

    let err = result.expect_err("request must error when server exceeds timeout");
    assert!(matches!(err, Error::Timeout));

    // Lower bound: must not have errored before the configured timeout.
    assert!(
        elapsed >= Duration::from_millis(800),
        "request errored before the timeout could engage (took {elapsed:?})",
    );
    // Upper bound: must not have hung past the configured timeout.
    assert!(
        elapsed < Duration::from_millis(2_500),
        "request did not honor the timeout (took {elapsed:?})",
    );

    // Server must have actually received the request (one increment via
    // `maybe_rate_limit` before the handler stalls).
    assert_eq!(
        *state.request_count.lock().await,
        1,
        "exactly one request should have reached the mock"
    );
}

#[rstest]
#[tokio::test]
async fn test_get_orders_rejects_asset_filter_without_market() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);
    let asset_id = "71321045679252212594626385532706912750332728571942532289631379312455583992563";

    let params = GetOrdersParams {
        asset_id: Some(asset_id.to_string()),
        ..Default::default()
    };

    let error = client.get_orders(params).await.unwrap_err();

    assert!(matches!(
        error,
        Error::BadRequest(reason)
            if reason == "supply the market condition ID in `market` when filtering orders by `asset_id`"
    ));
    assert_eq!(*state.request_count.lock().await, 0);
}

#[rstest]
#[case::market("market")]
#[case::id("id")]
#[tokio::test]
async fn test_get_orders_preserves_single_filter(#[case] filter: &str) {
    let state = TestServerState::default();
    let mut page = load_json("http_open_orders_page.json");
    let rows = page["data"].as_array_mut().unwrap();
    rows.truncate(1);
    let id = rows[0]["id"].as_str().unwrap().to_string();
    let value = rows[0][filter].as_str().unwrap().to_string();
    state.orders_pages.lock().await.push_back(page);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let params = GetOrdersParams {
        id: (filter == "id").then(|| value.clone()),
        market: (filter == "market").then(|| value.clone()),
        ..Default::default()
    };

    let orders = client.get_orders(params).await.unwrap();
    let ids: Vec<_> = orders.iter().map(|order| order.id.as_str()).collect();

    assert_eq!(ids, [id.as_str()]);
    assert_eq!(
        *state.orders_query_log.lock().await,
        [HashMap::from([
            (filter.to_string(), value),
            ("next_cursor".to_string(), "MA==".to_string()),
        ])]
    );
}

#[rstest]
#[case::unfiltered(false)]
#[case::market_and_asset(true)]
#[tokio::test]
async fn test_get_orders_auto_paginates_multiple_pages(#[case] filter_orders: bool) {
    let market = "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917";
    let asset_id = "71321045679252212594626385532706912750332728571942532289631379312455583992563";
    let state = TestServerState::default();

    // Page 1: one order, cursor points to page 2
    let page1 = json!({
        "data": [{
            "associate_trades": [],
            "id": "0xpage1order000000000000000000000000000000000000000000000000000001",
            "status": "LIVE",
            "market": market,
            "original_size": "100.0000",
            "outcome": "Yes",
            "maker_address": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "owner": "00000000-0000-0000-0000-000000000001",
            "price": "0.5000",
            "side": "BUY",
            "size_matched": "0.0000",
            "asset_id": asset_id,
            "expiration": null,
            "order_type": "GTC",
            "created_at": 1_703_875_200_001_u64
        }],
        "next_cursor": "cGFnZTI="
    });
    // Page 2: one order, terminal cursor
    let page2 = json!({
        "data": [{
            "associate_trades": [],
            "id": "0xpage2order000000000000000000000000000000000000000000000000000002",
            "status": "LIVE",
            "market": market,
            "original_size": "50.0000",
            "outcome": "Yes",
            "maker_address": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "owner": "00000000-0000-0000-0000-000000000001",
            "price": "0.4000",
            "side": "SELL",
            "size_matched": "0.0000",
            "asset_id": asset_id,
            "expiration": null,
            "order_type": "GTC",
            "created_at": 1_703_875_200_002_u64
        }],
        "next_cursor": "LTE="
    });
    state.orders_pages.lock().await.push_back(page1);
    state.orders_pages.lock().await.push_back(page2);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let params = GetOrdersParams {
        market: filter_orders.then(|| market.to_string()),
        asset_id: filter_orders.then(|| asset_id.to_string()),
        ..Default::default()
    };

    let orders = client.get_orders(params).await.unwrap();

    assert_eq!(orders.len(), 2, "Expected both pages to be combined");
    assert_eq!(
        orders[0].id,
        "0xpage1order000000000000000000000000000000000000000000000000000001"
    );
    assert_eq!(
        orders[1].id,
        "0xpage2order000000000000000000000000000000000000000000000000000002"
    );
    assert_eq!(*state.request_count.lock().await, 2);
    let queries = state.orders_query_log.lock().await;
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries[0].get("next_cursor").map(String::as_str),
        Some("MA==")
    );
    assert_eq!(
        queries[1].get("next_cursor").map(String::as_str),
        Some("cGFnZTI=")
    );

    for query in queries.iter() {
        assert_eq!(
            query.get("market").map(String::as_str),
            filter_orders.then_some(market)
        );
        assert_eq!(
            query.get("asset_id").map(String::as_str),
            filter_orders.then_some(asset_id)
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_get_orders_stops_on_empty_cursor() {
    let state = TestServerState::default();
    let mut page = load_json("http_open_orders_page.json");
    page["next_cursor"] = json!("");
    state.orders_pages.lock().await.push_back(page);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let orders = client.get_orders(GetOrdersParams::default()).await.unwrap();
    let ids: Vec<_> = orders.iter().map(|order| order.id.as_str()).collect();

    assert_eq!(
        ids,
        [
            "0xaaaa000000000000000000000000000000000000000000000000000000000001",
            "0xbbbb000000000000000000000000000000000000000000000000000000000002",
        ]
    );
    assert_eq!(*state.request_count.lock().await, 1);
}

#[rstest]
#[tokio::test]
async fn test_get_orders_errors_on_repeated_caller_cursor() {
    let state = TestServerState::default();
    let mut page = load_json("http_open_orders_page.json");
    page["next_cursor"] = json!("custom_cursor");
    state.orders_pages.lock().await.push_back(page);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let params = GetOrdersParams {
        next_cursor: Some("custom_cursor".to_string()),
        ..Default::default()
    };

    let error = client.get_orders(params).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "decode error: /data/orders pagination cursor did not advance from \"custom_cursor\""
    );
    assert_eq!(*state.request_count.lock().await, 1);
}

#[rstest]
#[tokio::test]
async fn test_get_orders_rejects_recurrence_of_initial_cursor() {
    let state = TestServerState::default();
    let mut first = load_json("http_open_orders_page.json");
    first["next_cursor"] = json!("cursor-a");
    let mut second = load_json("http_open_orders_page.json");
    second["next_cursor"] = json!("MA==");
    state.orders_pages.lock().await.extend([first, second]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let error = client
        .get_orders(GetOrdersParams::default())
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "decode error: /data/orders pagination repeated cursor \"MA==\""
    );
    assert_eq!(*state.request_count.lock().await, 2);
}

#[rstest]
#[tokio::test]
async fn test_get_trades_errors_on_absent_cursor() {
    let state = TestServerState::default();
    let mut page1 = load_json("http_trades_page.json");
    page1["next_cursor"] = json!("page-2");
    let mut page2 = load_json("http_trades_page.json");
    page2["data"][0]["id"] = json!("trade-0x002");
    page2.as_object_mut().unwrap().remove("next_cursor");
    state.trades_pages.lock().await.push_back(page1);
    state.trades_pages.lock().await.push_back(page2);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let error = client
        .get_trades(GetTradesParams::default())
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "decode error: /data/trades response omitted next_cursor"
    );
    assert_eq!(*state.request_count.lock().await, 2);
}

#[rstest]
#[tokio::test]
async fn test_get_trades_errors_on_repeated_caller_cursor() {
    let state = TestServerState::default();
    let mut page = load_json("http_trades_page.json");
    page["next_cursor"] = json!("custom_cursor");
    state.trades_pages.lock().await.push_back(page);

    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let params = GetTradesParams {
        next_cursor: Some("custom_cursor".to_string()),
        ..Default::default()
    };

    let error = client.get_trades(params).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "decode error: /data/trades pagination cursor did not advance from \"custom_cursor\""
    );
    assert_eq!(*state.request_count.lock().await, 1);
}

#[rstest]
#[tokio::test]
async fn test_post_order_sends_order_body() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let order = load_json("http_signed_order.json");
    let order: PolymarketOrder = serde_json::from_value(order).unwrap();

    client
        .post_order(&order, PolymarketOrderType::GTC, false)
        .await
        .unwrap();

    let body = state.last_body.lock().await;
    let body = body.as_ref().unwrap();
    assert!(body.get("order").is_some(), "Body must contain 'order'");
    assert!(body.get("owner").is_some(), "Body must contain 'owner'");
    assert!(
        body.get("orderType").is_some(),
        "Body must contain 'orderType'"
    );
}

#[rstest]
#[tokio::test]
async fn test_get_gamma_markets_bare_array_response() {
    let state = TestServerState::default();
    let gamma_market = load_json("gamma_market.json");
    *state.gamma_response.lock().await = Some(json!([gamma_market]));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_client(&addr);

    let markets = client
        .get_gamma_markets(GetGammaMarketsParams::default())
        .await
        .unwrap();

    assert_eq!(markets.len(), 1);
    assert_eq!(
        markets[0].condition_id,
        "0x78443f961b9a65869dcb39359de9960165c7e5cbad0904eac7f29cd77872a63b"
    );
}

#[rstest]
#[tokio::test]
async fn test_gamma_http_error_preserves_status_and_clean_reason() {
    let state = TestServerState::default();
    *state.gamma_error_response.lock().await = Some((
        StatusCode::FORBIDDEN,
        json!({"error": "Gamma request forbidden"}),
    ));

    let addr = start_mock_server(state).await;
    let client = create_gamma_client(&addr);

    let error = client
        .get_gamma_markets(GetGammaMarketsParams::default())
        .await
        .unwrap_err();

    assert!(matches!(
        &error,
        Error::Http {
            status: 403,
            message,
            ..
        } if message == "Gamma request forbidden"
    ));
    assert!(error.is_auth_error());
    assert!(!error.is_retryable());
    assert_eq!(error.strategy_reason(), "Gamma request forbidden");
}

#[rstest]
#[tokio::test]
async fn test_get_gamma_markets_wrapped_data_response() {
    let state = TestServerState::default();
    let gamma_market = load_json("gamma_market.json");
    *state.gamma_response.lock().await = Some(json!({"data": [gamma_market]}));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_client(&addr);

    let markets = client
        .get_gamma_markets(GetGammaMarketsParams::default())
        .await
        .unwrap();

    assert_eq!(markets.len(), 1);
    assert_eq!(
        markets[0].condition_id,
        "0x78443f961b9a65869dcb39359de9960165c7e5cbad0904eac7f29cd77872a63b"
    );
}

#[rstest]
#[case(vec!["0xcond1", "0xcond2"], vec!["0xcond1", "0xcond2"])]
#[case(vec![" 0xcond1 ", " 0xcond2 "], vec!["0xcond1", "0xcond2"])]
#[tokio::test]
async fn test_get_gamma_markets_sends_repeated_list_filters(
    #[case] input_values: Vec<&str>,
    #[case] expected_values: Vec<&str>,
) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(json!([]));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_client(&addr);

    client
        .get_gamma_markets(GetGammaMarketsParams {
            condition_ids: Some(input_values.iter().map(ToString::to_string).collect()),
            clob_token_ids: Some(input_values.iter().map(ToString::to_string).collect()),
            question_ids: Some(input_values.iter().map(ToString::to_string).collect()),
            limit: Some(250),
            ..Default::default()
        })
        .await
        .unwrap();

    let log = state.gamma_markets_query_pair_log.lock().await;
    let pairs = log.first().expect("expected one /markets request");
    let condition_ids: Vec<&str> = pairs
        .iter()
        .filter_map(|(key, value)| (key == "condition_ids").then_some(value.as_str()))
        .collect();
    let clob_token_ids: Vec<&str> = pairs
        .iter()
        .filter_map(|(key, value)| (key == "clob_token_ids").then_some(value.as_str()))
        .collect();
    let question_ids: Vec<&str> = pairs
        .iter()
        .filter_map(|(key, value)| (key == "question_ids").then_some(value.as_str()))
        .collect();

    assert_eq!(condition_ids, expected_values);
    assert_eq!(clob_token_ids, expected_values);
    assert_eq!(question_ids, expected_values);
    assert!(
        pairs
            .iter()
            .any(|(key, value)| key == "limit" && value == "250")
    );
}

#[rstest]
#[tokio::test]
async fn test_load_by_slugs_does_not_set_initialized() {
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "test-slug",
        "0xcondition_a",
        ["11111111111111111111", "22222222222222222222"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("test-slug".to_string(), json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    provider
        .load_by_slugs(vec!["test-slug".to_string()])
        .await
        .unwrap();

    let expected_tokens = ["11111111111111111111", "22222222222222222222"]
        .into_iter()
        .map(|token_id| {
            let instrument_id = InstrumentId::from(format!("0xcondition_a-{token_id}.POLYMARKET"));
            let instrument = provider.store().find(&instrument_id).unwrap().clone();
            (Ustr::from(token_id), instrument)
        })
        .collect::<AHashMap<_, _>>();

    assert_eq!(provider.store().count(), 2);
    assert!(
        !provider.store().is_initialized(),
        "load_by_slugs must not mark the store as initialized"
    );

    for (token_id, instrument) in &expected_tokens {
        assert_eq!(provider.get_by_token_id(token_id), Some(instrument));
    }

    assert_eq!(provider.build_token_map(), expected_tokens);
}

#[rstest]
#[tokio::test]
async fn test_load_by_slugs_then_load_triggers_load_all_fallback() {
    let state = TestServerState::default();
    let slug_market = gamma_market_with_slug(
        "slug-a",
        "0xcondition_slug_a",
        ["33333333333333333333", "44444444444444444444"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("slug-a".to_string(), json!([slug_market]));

    let bulk_market = gamma_market_with_slug(
        "slug-bulk",
        "0xcondition_bulk",
        ["55555555555555555555", "66666666666666666666"],
    );
    *state.gamma_response.lock().await = Some(json!([bulk_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    provider
        .load_by_slugs(vec!["slug-a".to_string()])
        .await
        .unwrap();
    assert_eq!(provider.store().count(), 2);

    // load() for an unknown ID triggers load_all since store is not initialized
    let unknown_id = InstrumentId::from("UNKNOWN-UNKNOWN.POLYMARKET");
    let result = provider.load(&unknown_id, None).await;

    // load_all was called (store is now initialized), but unknown instrument still not found
    assert!(result.is_err());
    assert!(provider.store().is_initialized());
    // The bulk market instruments were loaded by the fallback
    assert!(provider.store().count() >= 2);
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_by_slugs_all_fail_returns_error() {
    let state = TestServerState::default();
    state
        .gamma_force_error
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let result = client
        .request_instruments_by_slugs(vec!["bad-slug-a".to_string(), "bad-slug-b".to_string()])
        .await;

    assert!(result.is_err(), "All-slug failure must propagate as error");
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("slug requests failed"),
    );
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_by_slugs_partial_failure_succeeds() {
    let state = TestServerState::default();
    let good_market = gamma_market_with_slug(
        "good-slug",
        "0xcondition_good",
        ["77777777777777777777", "88888888888888888888"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("good-slug".to_string(), json!([good_market]));
    // "bad-slug" has no slug entry and force_error is off, so it returns [] (no markets)

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_slugs(vec!["good-slug".to_string(), "bad-slug".to_string()])
        .await
        .unwrap();

    assert_eq!(
        instruments.len(),
        2,
        "good-slug produces 2 instruments (Yes/No)"
    );
}

fn gamma_event_with_markets(slug: &str, markets: &[Value]) -> Value {
    json!({
        "id": "evt-test-001",
        "slug": slug,
        "title": format!("Event for {slug}"),
        "active": true,
        "closed": false,
        "markets": markets
    })
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_slug_filter() {
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "filter-slug",
        "0xcondition_filter",
        ["10000000000000000001", "10000000000000000002"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("filter-slug".to_string(), json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let filter = MarketSlugFilter::from_slugs(vec!["filter-slug".to_string()]);
    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    provider.load_all(None).await.unwrap();

    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_gamma_query_filter() {
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "query-market",
        "0xcondition_query",
        ["20000000000000000001", "20000000000000000002"],
    );
    // The gamma_response is returned for non-slug market queries
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let filter = GammaQueryFilter::new(GetGammaMarketsParams {
        active: Some(true),
        volume_num_min: Some(dec!(1000)),
        ..Default::default()
    });

    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    provider.load_all(None).await.unwrap();

    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_all_without_filter_loads_everything() {
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "bulk-market",
        "0xcondition_bulk_all",
        ["30000000000000000001", "30000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    // No filter - should use bulk loading
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    provider.load_all(None).await.unwrap();

    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_slug_filter_re_evaluated_each_cycle() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = TestServerState::default();
    let market_a = gamma_market_with_slug(
        "slug-cycle-a",
        "0xcondition_cycle_a",
        ["40000000000000000001", "40000000000000000002"],
    );
    let market_b = gamma_market_with_slug(
        "slug-cycle-b",
        "0xcondition_cycle_b",
        ["40000000000000000003", "40000000000000000004"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("slug-cycle-a".to_string(), json!([market_a]));
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("slug-cycle-b".to_string(), json!([market_b]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();
    let filter = MarketSlugFilter::new(move || {
        let n = counter_clone.fetch_add(1, Ordering::Relaxed);
        if n == 0 {
            vec!["slug-cycle-a".to_string()]
        } else {
            vec!["slug-cycle-b".to_string()]
        }
    });

    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    // First cycle: loads slug-cycle-a
    provider.load_all(None).await.unwrap();
    assert_eq!(provider.store().count(), 2);

    // Second cycle: re-evaluates closure, loads slug-cycle-b instead
    provider.load_all(None).await.unwrap();
    assert_eq!(provider.store().count(), 2);
    assert_eq!(counter.load(Ordering::Relaxed), 2);
}

#[rstest]
#[tokio::test]
async fn test_set_filter_then_clear_reverts() {
    let state = TestServerState::default();
    let slug_market = gamma_market_with_slug(
        "filtered-slug",
        "0xcondition_filtered",
        ["50000000000000000001", "50000000000000000002"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("filtered-slug".to_string(), json!([slug_market]));

    let bulk_market = gamma_market_with_slug(
        "bulk-after-clear",
        "0xcondition_bulk_clear",
        ["50000000000000000003", "50000000000000000004"],
    );
    *state.gamma_response.lock().await = Some(json!([bulk_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    // Set a filter and load
    let filter = MarketSlugFilter::from_slugs(vec!["filtered-slug".to_string()]);
    provider.add_filter(Arc::new(filter));
    provider.load_all(None).await.unwrap();
    assert_eq!(provider.store().count(), 2);

    // Clear filters and load again - should use bulk loading
    provider.clear_filters();
    provider.load_all(None).await.unwrap();
    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_event_slug_filter() {
    let state = TestServerState::default();

    let market1 = gamma_market_with_slug(
        "event-market-1",
        "0xcondition_evtm1",
        ["60000000000000000001", "60000000000000000002"],
    );
    let market2 = gamma_market_with_slug(
        "event-market-2",
        "0xcondition_evtm2",
        ["60000000000000000003", "60000000000000000004"],
    );
    let event = gamma_event_with_markets("test-event", &[market1, market2]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("test-event".to_string(), json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let filter = EventSlugFilter::from_slugs(vec!["test-event".to_string()]);
    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    provider.load_all(None).await.unwrap();

    // 2 markets × 2 outcomes = 4 instruments
    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_uses_instrument_config_event_slugs() {
    let state = TestServerState::default();

    let market1 = gamma_market_with_slug(
        "config-event-market-1",
        "0xcondition_cfg_evt1",
        ["61000000000000000001", "61000000000000000002"],
    );
    let market2 = gamma_market_with_slug(
        "config-event-market-2",
        "0xcondition_cfg_evt2",
        ["61000000000000000003", "61000000000000000004"],
    );
    let event = gamma_event_with_markets("config-event", &[market1, market2]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("config-event".to_string(), json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        event_slugs: Some(vec!["config-event".to_string()]),
        load_all: true,
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();

    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_uses_instrument_config_series_ids() {
    let state = TestServerState::default();

    let market1 = gamma_market_with_slug(
        "series-market-1",
        "0xcondition_series1",
        ["62000000000000000001", "62000000000000000002"],
    );
    let market2 = gamma_market_with_slug(
        "series-market-2",
        "0xcondition_series2",
        ["62000000000000000003", "62000000000000000004"],
    );
    let event = gamma_event_with_markets("series-event", &[market1, market2]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![10684, 10192]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();

    // 2 markets × 2 outcomes = 4 instruments
    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());

    let log = state.gamma_events_query_pair_log.lock().await;
    let mut actual = log[0].clone();
    actual.sort();
    let expected = vec![
        ("active".to_string(), "true".to_string()),
        ("closed".to_string(), "false".to_string()),
        ("limit".to_string(), "500".to_string()),
        ("series_id".to_string(), "10192".to_string()),
        ("series_id".to_string(), "10684".to_string()),
    ];
    assert_eq!(actual, expected);
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_composes_series_ids_with_filters() {
    let state = TestServerState::default();

    let filtered_market = gamma_market_with_slug(
        "tag-market",
        "0xcondition_tag",
        ["63000000000000000001", "63000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    let series_market = gamma_market_with_slug(
        "series-market",
        "0xcondition_series",
        ["63000000000000000003", "63000000000000000004"],
    );
    let event = gamma_event_with_markets("series-event", &[series_market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();

    // The tag-filtered market and the series market both load: 2 markets × 2 outcomes.
    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());

    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.get("tag_id").is_some_and(|value| value == "84")),
        "tag_id filter should still be queried alongside series scope"
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_uses_rust_event_slug_builder_result() {
    let event_slug_builder = PolymarketUpDownEventSlugConfig {
        assets: vec!["btc".to_string()],
        interval_mins: 5,
        periods: 2,
        start_offset_periods: 0,
    };

    let event_slugs = event_slug_builder
        .build_event_slugs()
        .expect("event slugs should build");
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "builder-event-market",
        "0xcondition_builder_evt",
        ["61200000000000000001", "61200000000000000002"],
    );
    let mut event_responses = state.gamma_event_slug_responses.lock().await;

    for event_slug in event_slugs {
        let event = gamma_event_with_markets(&event_slug, std::slice::from_ref(&market));
        event_responses.insert(event_slug, json!([event]));
    }

    drop(event_responses);

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        event_slug_builder: Some(event_slug_builder),
        load_all: true,
        ..PolymarketInstrumentProviderConfig::default()
    };

    let instruments =
        nautilus_polymarket::providers::fetch_configured_instruments(&http_client, &config, &[])
            .await
            .expect("builder result should fetch instruments");

    assert_eq!(instruments.len(), 2);
    assert!(instruments.iter().all(|instrument| {
        instrument
            .id()
            .to_string()
            .contains("0xcondition_builder_evt")
    }));
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_composes_series_ids_with_registered_filters() {
    let state = TestServerState::default();

    // Served for the registered `TagFilter`; the series markets arrive via `/events`.
    let filtered_market = gamma_market_with_slug(
        "registered-tag-market",
        "0xcondition_registered_tag",
        ["66000000000000000001", "66000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    let series_market = gamma_market_with_slug(
        "registered-series-market",
        "0xcondition_registered_series",
        ["66000000000000000003", "66000000000000000004"],
    );
    let event = gamma_event_with_markets("registered-series-event", &[series_market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::with_filter(
        http_client,
        Some(config),
        Arc::new(TagFilter::from_tag_id(84)),
    )
    .unwrap();

    provider.initialize(false).await.unwrap();

    // Bootstrap must match what the interval refresh would return: both scopes,
    // 2 markets x 2 outcomes.
    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());

    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.get("tag_id").is_some_and(|value| value == "84")),
        "registered filter should still be queried alongside the series scope"
    );
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_bootstraps_from_filters_alone() {
    let state = TestServerState::default();

    let filtered_market = gamma_market_with_slug(
        "filters-only-market",
        "0xcondition_filters_only",
        ["69000000000000000001", "69000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();

    // A filters map bounds the universe on its own, so it bootstraps without
    // needing load_all or a slug/series scope alongside it.
    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());

    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.get("tag_id").is_some_and(|value| value == "84")),
        "the filters map must drive a bounded query rather than being skipped"
    );
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_bootstraps_from_registered_filter_alone() {
    let state = TestServerState::default();

    let filtered_market = gamma_market_with_slug(
        "registered-only-market",
        "0xcondition_registered_only",
        ["69000000000000000003", "69000000000000000004"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::with_filter(
        http_client,
        None,
        Arc::new(TagFilter::from_tag_id(84)),
    )
    .unwrap();

    provider.initialize(false).await.unwrap();

    // Registered filters live on the provider rather than the config, so the config
    // predicate cannot observe them and the bootstrap gate must widen for them too.
    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());

    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.get("tag_id").is_some_and(|value| value == "84")),
        "a registered filter must drive a bounded query rather than being skipped"
    );
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_ignores_accept_only_registered_filter() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "accept-only-market",
        "0xcondition_accept_only",
        ["69000000000000000011", "69000000000000000012"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::with_filter(
        http_client,
        None,
        Arc::new(PredicateFilter::new("accept-all", |_| true)),
    )
    .unwrap();

    provider.initialize(false).await.unwrap();

    // An accept-only filter does enter the bootstrap and does clear the store, but sources no
    // query, so nothing loads. The latch is then withheld: marking the store initialized would
    // short-circuit the next `initialize(false)` and strand the provider empty.
    assert_eq!(provider.store().count(), 0);
    assert!(!provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_does_not_latch_filters_map_with_accept_only_filter() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "map-and-accept-only",
        "0xcondition_map_accept_only",
        ["69000000000000000015", "69000000000000000016"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::with_filter(
        http_client,
        Some(config),
        Arc::new(PredicateFilter::new("accept-all", |_| true)),
    )
    .unwrap();

    provider.initialize(false).await.unwrap();

    // Registered filters take precedence over the `filters` map, so the map never runs and
    // nothing loads. The latch must still be withheld even though `should_load_all()` reports
    // true because of that ignored map.
    assert_eq!(provider.store().count(), 0);
    assert!(!provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_ignores_registered_filter_with_empty_slugs() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "empty-slug-market",
        "0xcondition_empty_slug",
        ["69000000000000000013", "69000000000000000014"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::with_filter(
        http_client,
        None,
        Arc::new(MarketSlugFilter::from_slugs(Vec::new())),
    )
    .unwrap();

    provider.initialize(false).await.unwrap();

    // `fetch_instruments` skips empty slug collections, so nothing loads and the latch is
    // withheld. A dynamic slug filter can be empty for the current period and yield slugs on a
    // later cycle, so latching here would strand the store permanently.
    assert_eq!(provider.store().count(), 0);
    assert!(!provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_composes_filters_with_load_ids() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "filters-and-ids-market",
        "0xcondition_filters_and_ids",
        ["69000000000000000005", "69000000000000000006"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        // Deliberately outside the filtered result so `load_ids` cannot short-circuit
        // on an instrument the filter query already placed in the store.
        load_ids: Some(vec![InstrumentId::from(
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-69000000000000000009.POLYMARKET",
        )]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();

    assert!(provider.store().is_initialized());

    // The discriminating assertion: each scope issues its own query. Pairing filters
    // with load_ids previously ran the condition-ID lookup alone.
    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.get("tag_id").is_some_and(|value| value == "84")),
        "the filters map must still be queried when load_ids is also configured"
    );
    assert!(
        markets_queries
            .iter()
            .any(|params| params.contains_key("condition_ids")),
        "load_ids must still be queried when filters is also configured"
    );
}

#[rstest]
#[tokio::test]
async fn test_provider_load_does_not_mark_partial_scoped_store_initialized() {
    let state = TestServerState::default();

    let filtered_market = gamma_market_with_slug(
        "clobber-tag-market",
        "0xcondition_clobber_tag",
        ["67000000000000000001", "67000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    // The bulk filtered load succeeds, then the additive series scope fails, which
    // is exactly the partially-loaded, still-uninitialized state.
    state
        .gamma_events_force_error
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider
        .initialize(false)
        .await
        .expect_err("series failure should surface");
    assert!(!provider.store().is_initialized());

    // An auto-load miss must not fall back to a full-universe load on a scoped
    // provider: that would mark the store initialized and make the retrying
    // `initialize(false)` skip the series scope it still owes.
    let unknown = InstrumentId::from("0xcondition_absent-67000000000000000009.POLYMARKET");
    provider
        .load(&unknown, None)
        .await
        .expect_err("unknown instrument should not resolve");

    assert!(
        !provider.store().is_initialized(),
        "scoped provider must stay uninitialized so the failed scope is retried"
    );
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_retries_scopes_after_series_failure() {
    let state = TestServerState::default();

    let filtered_market = gamma_market_with_slug(
        "retry-tag-market",
        "0xcondition_retry_tag",
        ["65000000000000000001", "65000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    // The bulk filtered load succeeds, then the additive series scope fails.
    state
        .gamma_events_force_error
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider
        .initialize(false)
        .await
        .expect_err("series failure should surface");

    // A partially loaded store must not look initialized, otherwise the retry
    // below short-circuits and the series scope never loads.
    assert!(!provider.store().is_initialized());

    let series_market = gamma_market_with_slug(
        "retry-series-market",
        "0xcondition_retry_series",
        ["65000000000000000003", "65000000000000000004"],
    );
    let event = gamma_event_with_markets("retry-series-event", &[series_market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));
    state
        .gamma_events_force_error
        .store(false, std::sync::atomic::Ordering::Relaxed);

    provider
        .initialize(false)
        .await
        .expect("retry should complete every scope");

    // Both scopes now present: 2 markets × 2 outcomes.
    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_uses_series_ids() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "fetch-series-market",
        "0xcondition_fetch_series",
        ["64000000000000000001", "64000000000000000002"],
    );
    let event = gamma_event_with_markets("fetch-series-event", &[market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![10684, 10192]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let instruments =
        nautilus_polymarket::providers::fetch_configured_instruments(&http_client, &config, &[])
            .await
            .expect("series scope should fetch instruments");

    assert_eq!(instruments.len(), 2);
    assert!(instruments.iter().all(|instrument| {
        instrument
            .id()
            .to_string()
            .contains("0xcondition_fetch_series")
    }));

    let log = state.gamma_events_query_pair_log.lock().await;
    let mut actual = log[0].clone();
    actual.sort();
    let expected = vec![
        ("active".to_string(), "true".to_string()),
        ("closed".to_string(), "false".to_string()),
        ("limit".to_string(), "500".to_string()),
        ("series_id".to_string(), "10192".to_string()),
        ("series_id".to_string(), "10684".to_string()),
    ];
    assert_eq!(actual, expected);
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_composes_filters_with_series_scope() {
    let state = TestServerState::default();

    // Served for the `TagFilter` query; the series markets arrive via `/events`.
    let filtered_market = gamma_market_with_slug(
        "fetch-tag-market",
        "0xcondition_fetch_tag",
        ["64100000000000000001", "64100000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    let series_market = gamma_market_with_slug(
        "fetch-series-market",
        "0xcondition_fetch_series",
        ["64100000000000000003", "64100000000000000004"],
    );
    let event = gamma_event_with_markets("fetch-series-event", &[series_market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let filters: Vec<Arc<dyn InstrumentFilter>> = vec![Arc::new(TagFilter::from_tag_id(84))];

    let instruments = nautilus_polymarket::providers::fetch_configured_instruments(
        &http_client,
        &config,
        &filters,
    )
    .await
    .expect("filters should compose with the series scope");

    // Both scopes load: the tag-filtered market and the series market, 2 outcomes each.
    assert_eq!(instruments.len(), 4);
    assert!(
        instruments.iter().any(|instrument| instrument
            .id()
            .to_string()
            .contains("0xcondition_fetch_tag")),
        "filter-selected market should not be dropped by the series scope"
    );
    assert!(instruments.iter().any(|instrument| {
        instrument
            .id()
            .to_string()
            .contains("0xcondition_fetch_series")
    }));

    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.get("tag_id").is_some_and(|value| value == "84")),
        "tag_id filter should still be queried alongside the series scope"
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_composes_load_ids_with_series_scope() {
    let state = TestServerState::default();

    // No bulk scope is configured, so `/markets` only serves the condition ID lookup.
    let load_id_market = gamma_market_with_slug(
        "fetch-ids-market",
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ["64200000000000000001", "64200000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([load_id_market]));

    let series_market = gamma_market_with_slug(
        "fetch-series-market",
        "0xcondition_fetch_series",
        ["64200000000000000003", "64200000000000000004"],
    );
    let event = gamma_event_with_markets("fetch-series-event", &[series_market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        load_ids: Some(vec![InstrumentId::from(
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-64200000000000000001.POLYMARKET",
        )]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let instruments =
        nautilus_polymarket::providers::fetch_configured_instruments(&http_client, &config, &[])
            .await
            .expect("load_ids should compose with the series scope");

    assert_eq!(instruments.len(), 4);
    assert!(
        instruments.iter().any(|instrument| instrument
            .id()
            .to_string()
            .contains("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")),
        "load_ids market should load alongside the series scope"
    );
    assert!(instruments.iter().any(|instrument| {
        instrument
            .id()
            .to_string()
            .contains("0xcondition_fetch_series")
    }));

    let markets_queries = state.gamma_markets_query_log.lock().await;
    assert!(
        markets_queries
            .iter()
            .any(|params| params.contains_key("condition_ids")),
        "load_ids should issue a condition_ids lookup"
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_load_ids_are_not_intersected_with_filters() {
    let state = TestServerState::default();

    let load_id_market = gamma_market_with_slug(
        "ids-outside-filter",
        "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        ["68000000000000000001", "68000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([load_id_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        filters: Some(HashMap::from([("tag_id".to_string(), "84".to_string())])),
        load_ids: Some(vec![InstrumentId::from(
            "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc-68000000000000000001.POLYMARKET",
        )]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    let instruments =
        nautilus_polymarket::providers::fetch_configured_instruments(&http_client, &config, &[])
            .await
            .expect("load_ids should fetch instruments");

    assert!(
        instruments.iter().any(|instrument| instrument
            .id()
            .to_string()
            .contains("0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")),
        "an explicitly named instrument must load even when it falls outside the filters"
    );

    // The discriminating assertion: the condition-ID lookup must carry no filter
    // params. Intersecting the two scopes silently drops IDs outside the filters.
    let markets_queries = state.gamma_markets_query_log.lock().await;
    let id_query = markets_queries
        .iter()
        .find(|params| params.contains_key("condition_ids"))
        .expect("a condition_ids query should have been issued");
    assert!(
        !id_query.contains_key("tag_id"),
        "load_ids must be queried by condition ID alone: {id_query:?}"
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_bootstraps_from_registered_filter_alone() {
    let state = TestServerState::default();

    let filtered_market = gamma_market_with_slug(
        "refresh-registered-only",
        "0xcondition_refresh_registered",
        ["69000000000000000007", "69000000000000000008"],
    );
    *state.gamma_response.lock().await = Some(json!([filtered_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let config = PolymarketInstrumentProviderConfig::default();
    let filters: Vec<Arc<dyn InstrumentFilter>> = vec![Arc::new(TagFilter::from_tag_id(84))];

    let instruments = nautilus_polymarket::providers::fetch_configured_instruments(
        &http_client,
        &config,
        &filters,
    )
    .await
    .expect("a registered filter should drive the refresh");

    // The refresh must return the same universe the bootstrap loads, otherwise the
    // first interval refresh would empty a filter-only provider.
    let mut ids = instruments
        .iter()
        .map(|instrument| instrument.id().to_string())
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(
        ids,
        vec![
            "0xcondition_refresh_registered-69000000000000000007.POLYMARKET".to_string(),
            "0xcondition_refresh_registered-69000000000000000008.POLYMARKET".to_string(),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_configured_instruments_keeps_series_rejected_by_registered_filter() {
    let state = TestServerState::default();

    let series_market = gamma_market_with_slug(
        "reject-series-market",
        "0xcondition_reject_series",
        ["69000000000000000001", "69000000000000000002"],
    );
    let event = gamma_event_with_markets("reject-series-event", &[series_market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![11312]),
        ..PolymarketInstrumentProviderConfig::default()
    };

    // Rejects everything. `accept` belongs to results of filter-driven queries, so it
    // must not reach instruments the series scope contributed -- otherwise a refresh
    // would drop what the provider bootstrap loaded unconditionally.
    let filters: Vec<Arc<dyn InstrumentFilter>> = vec![Arc::new(PredicateFilter::new(
        "reject-all",
        |_instrument| false,
    ))];

    let instruments = nautilus_polymarket::providers::fetch_configured_instruments(
        &http_client,
        &config,
        &filters,
    )
    .await
    .expect("series scope should fetch instruments");

    assert_eq!(
        instruments.len(),
        2,
        "series instruments must survive a registered filter that rejects them"
    );
    assert!(instruments.iter().all(|instrument| {
        instrument
            .id()
            .to_string()
            .contains("0xcondition_reject_series")
    }));
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_merges_event_and_market_slug_scopes() {
    let state = TestServerState::default();

    let event_market = gamma_market_with_slug(
        "scope-event-market",
        "0xcondition_scope_evt",
        ["61500000000000000001", "61500000000000000002"],
    );
    let event = gamma_event_with_markets("scope-event", &[event_market]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("scope-event".to_string(), json!([event]));

    let direct_market = gamma_market_with_slug(
        "scope-direct-market",
        "0xcondition_scope_direct",
        ["61500000000000000003", "61500000000000000004"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("scope-direct-market".to_string(), json!([direct_market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        event_slugs: Some(vec!["scope-event".to_string()]),
        market_slugs: Some(vec!["scope-direct-market".to_string()]),
        load_all: true,
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();

    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_provider_initialize_reload_adds_new_scoped_instruments_without_clearing_existing() {
    let state = TestServerState::default();

    let market1 = gamma_market_with_slug(
        "rotation-market-1",
        "0xcondition_rotation_evt1",
        ["62000000000000000001", "62000000000000000002"],
    );
    let event1 = gamma_event_with_markets("rotation-event", &[market1]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("rotation-event".to_string(), json!([event1]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        event_slugs: Some(vec!["rotation-event".to_string()]),
        load_all: true,
        ..PolymarketInstrumentProviderConfig::default()
    };

    let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();

    provider.initialize(false).await.unwrap();
    assert_eq!(provider.store().count(), 2);

    let market2 = gamma_market_with_slug(
        "rotation-market-2",
        "0xcondition_rotation_evt2",
        ["62000000000000000003", "62000000000000000004"],
    );
    let event2 = gamma_event_with_markets("rotation-event", &[market2]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("rotation-event".to_string(), json!([event2]));

    provider.initialize(true).await.unwrap();

    assert_eq!(
        provider.store().count(),
        4,
        "reload=true should add newly discovered scoped instruments without clearing previously loaded ones",
    );
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_composite_filter_combines_market_and_event_slugs() {
    let state = TestServerState::default();

    // Market slug response
    let market = gamma_market_with_slug(
        "composite-market",
        "0xcondition_composite_m",
        ["70000000000000000001", "70000000000000000002"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("composite-market".to_string(), json!([market]));

    // Event slug response with a different market
    let event_market = gamma_market_with_slug(
        "composite-event-market",
        "0xcondition_composite_e",
        ["70000000000000000003", "70000000000000000004"],
    );
    let event = gamma_event_with_markets("composite-event", &[event_market]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("composite-event".to_string(), json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let market_filter = MarketSlugFilter::from_slugs(vec!["composite-market".to_string()]);
    let event_filter = EventSlugFilter::from_slugs(vec!["composite-event".to_string()]);
    let mut provider = PolymarketInstrumentProvider::with_filters(
        http_client,
        None,
        vec![Arc::new(market_filter), Arc::new(event_filter)],
    )
    .unwrap();

    provider.load_all(None).await.unwrap();

    // 1 market slug (2 outcomes) + 1 event market (2 outcomes) = 4 instruments
    assert_eq!(provider.store().count(), 4);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_get_gamma_events_with_params() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "event-param-market",
        "0xcondition_evt_param",
        ["91000000000000000001", "91000000000000000002"],
    );
    let event = gamma_event_with_markets("event-from-params", &[market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_client(&addr);

    let events = client
        .get_gamma_events(GetGammaEventsParams {
            active: Some(true),
            featured: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].slug.as_deref(), Some("event-from-params"));
    assert_eq!(events[0].markets.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_gamma_event_fields_encode_exact_keyset_query() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let filters = HashMap::from(
        [
            ("active", "true"),
            ("closed", "false"),
            ("archived", "false"),
            ("id", "1,2"),
            ("slug", "event-a,event-b"),
            ("live", "true"),
            ("featured", "false"),
            ("cyom", "true"),
            ("title_search", "election"),
            ("liquidity_min", "1.25"),
            ("liquidity_max", "2.50"),
            ("volume_min", "3.75"),
            ("volume_max", "4.00"),
            ("start_date_min", "2026-01-01T00:00:00Z"),
            ("start_date_max", "2026-02-01T00:00:00Z"),
            ("end_date_min", "2026-03-01T00:00:00Z"),
            ("end_date_max", "2026-04-01T00:00:00Z"),
            ("start_time_min", "2026-01-01T01:00:00Z"),
            ("start_time_max", "2026-02-01T01:00:00Z"),
            ("tag_id", "10,20"),
            ("tag_slug", "politics"),
            ("exclude_tag_id", "30,40"),
            ("related_tags", "true"),
            ("tag_match", "all"),
            ("series_id", "50,60"),
            ("game_id", "70,80"),
            ("event_date", "2026-05-01"),
            ("event_week", "12"),
            ("featured_order", "true"),
            ("recurrence", "daily"),
            ("created_by", "alice,bob"),
            ("parent_event_id", "90"),
            ("include_children", "true"),
            ("partner_slug", "partner"),
            ("include_chat", "true"),
            ("include_template", "false"),
            ("include_best_lines", "true"),
            ("locale", "en"),
            ("order", "volume,liquidity"),
            ("ascending", "false"),
            ("limit", "500"),
            ("offset", "2"),
            ("max_events", "10"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    let params = build_gamma_event_params_from_hashmap(&filters).unwrap();

    client
        .request_instruments_by_event_params(params)
        .await
        .unwrap();

    let log = state.gamma_events_query_pair_log.lock().await;
    let mut actual = log[0].clone();
    actual.sort();
    let mut expected = vec![
        ("active".to_string(), "true".to_string()),
        ("archived".to_string(), "false".to_string()),
        ("ascending".to_string(), "false".to_string()),
        ("closed".to_string(), "false".to_string()),
        ("created_by".to_string(), "alice".to_string()),
        ("created_by".to_string(), "bob".to_string()),
        ("cyom".to_string(), "true".to_string()),
        (
            "end_date_max".to_string(),
            "2026-04-01T00:00:00Z".to_string(),
        ),
        (
            "end_date_min".to_string(),
            "2026-03-01T00:00:00Z".to_string(),
        ),
        ("event_date".to_string(), "2026-05-01".to_string()),
        ("event_week".to_string(), "12".to_string()),
        ("exclude_tag_id".to_string(), "30".to_string()),
        ("exclude_tag_id".to_string(), "40".to_string()),
        ("featured".to_string(), "false".to_string()),
        ("featured_order".to_string(), "true".to_string()),
        ("game_id".to_string(), "70".to_string()),
        ("game_id".to_string(), "80".to_string()),
        ("id".to_string(), "1".to_string()),
        ("id".to_string(), "2".to_string()),
        ("include_best_lines".to_string(), "true".to_string()),
        ("include_chat".to_string(), "true".to_string()),
        ("include_children".to_string(), "true".to_string()),
        ("include_template".to_string(), "false".to_string()),
        ("limit".to_string(), "500".to_string()),
        ("liquidity_max".to_string(), "2.50".to_string()),
        ("liquidity_min".to_string(), "1.25".to_string()),
        ("live".to_string(), "true".to_string()),
        ("locale".to_string(), "en".to_string()),
        ("order".to_string(), "volume,liquidity".to_string()),
        ("parent_event_id".to_string(), "90".to_string()),
        ("partner_slug".to_string(), "partner".to_string()),
        ("recurrence".to_string(), "daily".to_string()),
        ("related_tags".to_string(), "true".to_string()),
        ("series_id".to_string(), "50".to_string()),
        ("series_id".to_string(), "60".to_string()),
        ("slug".to_string(), "event-a".to_string()),
        ("slug".to_string(), "event-b".to_string()),
        (
            "start_date_max".to_string(),
            "2026-02-01T00:00:00Z".to_string(),
        ),
        (
            "start_date_min".to_string(),
            "2026-01-01T00:00:00Z".to_string(),
        ),
        (
            "start_time_max".to_string(),
            "2026-02-01T01:00:00Z".to_string(),
        ),
        (
            "start_time_min".to_string(),
            "2026-01-01T01:00:00Z".to_string(),
        ),
        ("tag_id".to_string(), "10".to_string()),
        ("tag_id".to_string(), "20".to_string()),
        ("tag_match".to_string(), "all".to_string()),
        ("tag_slug".to_string(), "politics".to_string()),
        ("title_search".to_string(), "election".to_string()),
        ("volume_max".to_string(), "4.00".to_string()),
        ("volume_min".to_string(), "3.75".to_string()),
    ];
    expected.sort();

    assert_eq!(actual, expected);
    assert!(!actual.iter().any(|(key, _)| key == "offset"));
    assert!(!actual.iter().any(|(key, _)| key == "max_events"));
}

#[rstest]
#[tokio::test]
async fn test_gamma_event_overlapping_tags_fail_before_http_request() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let params = GetGammaEventsParams {
        tag_id: Some(vec![10, 20]),
        exclude_tag_id: Some(vec![20, 30]),
        ..Default::default()
    };

    let err = client
        .request_instruments_by_event_params(params)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("cannot overlap"));
    assert!(state.gamma_events_query_pair_log.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_gamma_tags() {
    let state = TestServerState::default();
    *state.gamma_tags_response.lock().await = Some(load_json("gamma_tags.json"));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_client(&addr);

    let tags = client.get_gamma_tags().await.unwrap();

    assert_eq!(tags.len(), 5);
    assert_eq!(tags[0].id, "101259");
    assert_eq!(tags[0].label.as_deref(), Some("Health and Human Services"));
    assert_eq!(tags[1].slug.as_deref(), Some("sweeden"));
}

#[rstest]
#[tokio::test]
async fn test_get_public_search() {
    let state = TestServerState::default();
    *state.gamma_search_response.lock().await = Some(load_json("search_response.json"));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_client(&addr);

    let response = client
        .get_public_search(GetSearchParams {
            q: Some("bitcoin".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();

    // Real API returns no top-level "markets" key
    assert!(response.markets.is_none());

    let events = response.events.as_ref().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].markets.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_by_event_params(#[values(false, true)] mixed_protocols: bool) {
    let state = TestServerState::default();

    let mut event = load_json("gamma_event.json")[0].clone();
    let mut expected = Vec::new();

    for (index, market) in event["markets"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        let outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();

        let version = if mixed_protocols && index == 0 {
            "v2"
        } else {
            "v1"
        };

        market["version"] = json!(version);
        if version == "v2" {
            market["positionIds"] = json!(ids);
            market["clobTokenIds"] = json!("[\"101\",\"202\"]");
        }

        for (id, outcome) in ids.into_iter().zip(outcomes) {
            expected.push((
                market["conditionId"].as_str().unwrap().to_string(),
                id,
                outcome,
                version,
            ));
        }
    }

    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_event_params(GetGammaEventsParams {
            active: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(instruments.len(), 4);

    for (instrument, (condition, id, outcome, version)) in instruments.iter().zip(&expected) {
        assert_eq!(
            instrument.id().to_string(),
            format!("{condition}-{id}.POLYMARKET")
        );
        assert_eq!(instrument.raw_symbol().as_str(), id);
        let info = instrument.info().unwrap();
        assert_eq!(info.get_str("token_id"), Some(id.as_str()));
        assert_eq!(info.get_str("market_version"), Some(*version));

        let InstrumentAny::BinaryOption(binary) = instrument else {
            panic!("expected binary option")
        };

        assert_eq!(
            binary.outcome.as_ref().map(|value| value.as_str()),
            Some(outcome.as_str())
        );
    }

    let shared_event = instruments[0].info().unwrap().get("gamma_event").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(shared_event.as_str().unwrap()).unwrap(),
        event
    );
    let cloned = instruments[0].clone();
    for instrument in instruments.iter().chain([&cloned]) {
        let info = instrument.info().unwrap();
        assert!(std::ptr::eq(info.get("gamma_event").unwrap(), shared_event));
        assert_eq!(info.get_bool("closed"), Some(false));
    }
}

#[rstest]
#[tokio::test]
async fn test_request_events_by_params_accepts_composite_sports_game_id() {
    // Issue #4771: a single sports market carrying a composite `gameId` failed
    // the whole paginated event walk, discarding every page fetched so far.
    let state = TestServerState::default();
    *state.gamma_events_response.lock().await =
        Some(load_json("gamma_event_sports_composite_game_id.json"));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let events = client
        .request_events_by_params(GetGammaEventsParams::default())
        .await
        .unwrap();

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].game_id.as_deref(), Some("287011684"));
    assert_eq!(events[0].markets.len(), 2);
    assert_eq!(
        events[0].markets[0].game_id.as_deref(),
        Some("dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:STL:TEX")
    );
    assert_eq!(events[0].markets[1].game_id, None);
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_by_event_params_carries_composite_sports_game_id() {
    let state = TestServerState::default();
    *state.gamma_events_response.lock().await =
        Some(load_json("gamma_event_sports_composite_game_id.json"));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_event_params(GetGammaEventsParams::default())
        .await
        .unwrap();

    // Two markets, each producing a Yes and a No instrument. The first market
    // keeps its own composite game ID; the second has none and inherits the
    // event's.
    let game_ids: Vec<Option<String>> = instruments
        .iter()
        .map(|instrument| {
            let InstrumentAny::BinaryOption(binary) = instrument else {
                panic!("Expected BinaryOption, was {instrument:?}");
            };

            binary
                .info
                .as_ref()
                .expect("info should be present")
                .get_str("game_id")
                .map(str::to_string)
        })
        .collect();

    assert_eq!(
        game_ids,
        vec![
            Some("dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:STL:TEX".to_string()),
            Some("dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:STL:TEX".to_string()),
            Some("287011684".to_string()),
            Some("287011684".to_string()),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_by_search() {
    let state = TestServerState::default();
    *state.gamma_search_response.lock().await = Some(load_json("search_response.json"));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_search(GetSearchParams {
            q: Some("bitcoin".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();

    // search_response.json: no top-level markets, 1 event with 1 market (2 outcomes) = 2
    assert_eq!(instruments.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_request_tags() {
    let state = TestServerState::default();
    *state.gamma_tags_response.lock().await = Some(load_json("gamma_tags.json"));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let tags = client.request_tags().await.unwrap();
    assert_eq!(tags.len(), 5);
}

#[rstest]
#[tokio::test]
async fn test_load_ids_fetches_missing_instruments() {
    let state = TestServerState::default();
    let condition_id = "0x1111111111111111111111111111111111111111111111111111111111111111";

    let market = gamma_market_with_slug(
        "ids-market",
        condition_id,
        ["93000000000000000001", "93000000000000000002"],
    );
    // Use generic gamma response - condition_ids query hits /markets
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    // InstrumentId format: "{condition_id}-{token_id}.POLYMARKET"
    let instrument_id =
        InstrumentId::from(format!("{condition_id}-93000000000000000001.POLYMARKET"));
    provider.load_ids(&[instrument_id], None).await.unwrap();

    assert_eq!(provider.store().count(), 2);
}

#[rstest]
#[tokio::test]
async fn test_load_ids_skips_already_loaded() {
    let state = TestServerState::default();
    let condition_id = "0x2222222222222222222222222222222222222222222222222222222222222222";

    let market = gamma_market_with_slug(
        "preloaded-market",
        condition_id,
        ["94000000000000000001", "94000000000000000002"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("preloaded-market".to_string(), json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    // Pre-load
    provider
        .load_by_slugs(vec!["preloaded-market".to_string()])
        .await
        .unwrap();
    assert_eq!(provider.store().count(), 2);

    // load_ids with already-loaded ID should be a no-op
    let existing_id = InstrumentId::from(format!("{condition_id}-94000000000000000001.POLYMARKET"));
    provider.load_ids(&[existing_id], None).await.unwrap();

    // Count should still be 2 (no additional fetch)
    assert_eq!(provider.store().count(), 2);
}

#[rstest]
#[tokio::test]
async fn test_load_ids_chunks_at_100_condition_ids() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(json!([]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    let mut instrument_ids = Vec::with_capacity(250);
    let mut expected: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for i in 0..250 {
        let condition_id = format!("0x{i:064x}");
        expected.insert(condition_id.clone());
        let token_id =
            format!("100000000000000000000000000000000000000000000000000000000000{i:04}");
        instrument_ids.push(InstrumentId::from(
            format!("{condition_id}-{token_id}.POLYMARKET").as_str(),
        ));
    }

    provider.load_ids(&instrument_ids, None).await.unwrap();

    let log = state.gamma_markets_query_pair_log.lock().await;
    assert_eq!(log.len(), 3, "expected 3 chunked /markets requests");

    let mut chunk_sizes = Vec::with_capacity(3);
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for entry in log.iter() {
        let ids: Vec<&str> = entry
            .iter()
            .filter_map(|(key, value)| (key == "condition_ids").then_some(value.as_str()))
            .collect();
        assert!(
            !ids.is_empty(),
            "each chunk request must carry condition_ids"
        );
        chunk_sizes.push(ids.len());
        for id in ids {
            seen.insert(id.to_string());
        }
    }

    chunk_sizes.sort_by(|a, b| b.cmp(a));
    assert_eq!(chunk_sizes, vec![100, 100, 50]);
    assert_eq!(
        seen, expected,
        "union of chunks must cover all condition_ids"
    );
}

#[rstest]
#[tokio::test]
async fn test_load_ids_preserves_caller_filters_in_each_chunk() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(json!([]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    let mut instrument_ids = Vec::with_capacity(150);

    for i in 0..150 {
        let condition_id = format!("0x{i:064x}");
        let token_id =
            format!("200000000000000000000000000000000000000000000000000000000000{i:04}");
        instrument_ids.push(InstrumentId::from(
            format!("{condition_id}-{token_id}.POLYMARKET").as_str(),
        ));
    }

    let mut filters = HashMap::new();
    filters.insert("active".to_string(), "true".to_string());
    filters.insert("closed".to_string(), "false".to_string());

    provider
        .load_ids(&instrument_ids, Some(&filters))
        .await
        .unwrap();

    let log = state.gamma_markets_query_log.lock().await;
    assert_eq!(log.len(), 2, "150 ids should produce two chunks (100 + 50)");

    for entry in log.iter() {
        assert_eq!(entry.get("active").map(String::as_str), Some("true"));
        assert_eq!(entry.get("closed").map(String::as_str), Some("false"));
        assert!(entry.contains_key("condition_ids"));
    }
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_markets_paginated_uses_100_per_page() {
    let state = TestServerState::default();

    let make_page = |prefix: u8, n: usize| -> Value {
        let markets: Vec<Value> = (0..n)
            .map(|i| {
                gamma_market_with_slug(
                    &format!("{prefix}-{i}"),
                    &format!("0x{prefix}{i:063x}"),
                    [
                        &format!("3{prefix}000000000000000000000000000000000000000000000000000000000{i:04}"),
                        &format!("4{prefix}000000000000000000000000000000000000000000000000000000000{i:04}"),
                    ],
                )
            })
            .collect();

        json!(markets)
    };

    {
        let mut pages = state.gamma_markets_pages.lock().await;
        pages.push_back(json!({"markets": make_page(1, 100), "next_cursor": "cursor-1"}));
        pages.push_back(json!({"markets": make_page(2, 100), "next_cursor": "cursor-2"}));
        pages.push_back(json!({"markets": make_page(3, 37)}));
    }

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_params(GetGammaMarketsParams {
            limit: Some(500),
            offset: Some(150),
            ..Default::default()
        })
        .await
        .unwrap();

    let log = state.gamma_markets_query_log.lock().await;
    assert_eq!(
        log.len(),
        3,
        "expected 3 paginated /markets/keyset requests"
    );
    let cursors: Vec<&str> = log
        .iter()
        .map(|entry| entry.get("after_cursor").map_or("", String::as_str))
        .collect();
    assert_eq!(cursors, vec!["", "cursor-1", "cursor-2"]);

    for entry in log.iter() {
        assert_eq!(entry.get("limit").map(String::as_str), Some("100"));
        assert!(!entry.contains_key("offset"));
    }

    // The local offset spans two pages: 87 markets x 2 tokens each
    assert_eq!(instruments.len(), 174);
}

#[rstest]
#[case(0, None)]
#[case(7, None)]
#[case(100, None)]
#[case(101, None)]
#[case(7, Some(3))]
#[case(0, Some(200))]
#[case(0, Some(0))]
#[tokio::test]
async fn test_gamma_condition_ids_skip_redundant_cursor(
    #[case] offset: u32,
    #[case] max_markets: Option<u32>,
) {
    let state = TestServerState::default();
    let condition_ids: Vec<String> = (0..100).map(|i| format!("0x{i:064x}")).collect();

    let markets: Vec<Value> = condition_ids
        .iter()
        .enumerate()
        .map(|(i, condition_id)| {
            gamma_market_with_slug(
                &format!("market-{i}"),
                condition_id,
                [&format!("3{i:075}"), &format!("4{i:075}")],
            )
        })
        .collect();

    state.gamma_markets_pages.lock().await.push_back(json!({
        "markets": markets,
        "next_cursor": "a".repeat(216),
    }));
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let markets = client
        .request_markets_by_params(GetGammaMarketsParams {
            condition_ids: Some(condition_ids.clone()),
            offset: Some(offset),
            max_markets,
            ..Default::default()
        })
        .await
        .unwrap();

    let actual: Vec<&str> = markets
        .iter()
        .map(|market| market.condition_id.as_str())
        .collect();
    let expected: Vec<&str> = condition_ids
        .iter()
        .skip(offset as usize)
        .take(max_markets.map_or(usize::MAX, |maximum| maximum as usize))
        .map(String::as_str)
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(state.gamma_markets_query_log.lock().await.len(), 1);
}

#[rstest]
#[case(None, false)]
#[case(Some("0xfirst"), false)]
#[case(Some(" 0xfirst "), false)]
#[case(None, true)]
#[tokio::test]
async fn test_gamma_condition_ids_paginate_until_distinct_bound(
    #[case] duplicate: Option<&str>,
    #[case] missing: bool,
) {
    let state = TestServerState::default();
    let first = gamma_market_with_slug("first", "0xfirst", ["31", "41"]);
    let second = gamma_market_with_slug("second", "0xsecond", ["32", "42"]);

    {
        let mut pages = state.gamma_markets_pages.lock().await;
        pages.push_back(json!({"markets": [first], "next_cursor": "cursor-1"}));

        let next_cursor = if missing { None } else { Some("unused-cursor") };
        pages.push_back(json!({"markets": [second], "next_cursor": next_cursor}));
    }

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);
    let mut condition_ids = vec!["0xfirst".to_string(), "0xsecond".to_string()];
    if let Some(duplicate) = duplicate {
        condition_ids.push(duplicate.to_string());
    }

    if missing {
        condition_ids.push("0xmissing".to_string());
    }

    let markets = client
        .request_markets_by_params(GetGammaMarketsParams {
            condition_ids: Some(condition_ids),
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    let actual: Vec<&str> = markets
        .iter()
        .map(|market| market.condition_id.as_str())
        .collect();
    let log = state.gamma_markets_query_log.lock().await;
    assert_eq!(actual, vec!["0xfirst", "0xsecond"]);
    assert_eq!(log.len(), 2);
    assert!(!log[0].contains_key("after_cursor"));
    assert_eq!(
        log[1].get("after_cursor").map(String::as_str),
        Some("cursor-1")
    );
}

#[rstest]
#[tokio::test]
async fn test_gamma_condition_ids_empty_filter_rejected_before_http() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let error = client
        .request_markets_by_params(GetGammaMarketsParams {
            condition_ids: Some(Vec::new()),
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "decode error: condition_ids must contain non-empty values"
    );
    assert!(state.gamma_markets_query_log.lock().await.is_empty());
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn test_gamma_instruments_record_market_closure_state(#[case] closed: bool) {
    let state = TestServerState::default();
    let mut market = gamma_market_with_slug(
        "closure-state",
        "0xclosure000000000000000000000000000000000000000000000000000000001",
        [
            "31000000000000000000000000000000000000000000000000000000000001",
            "41000000000000000000000000000000000000000000000000000000000002",
        ],
    );
    market["closed"] = closed.into();
    state
        .gamma_markets_pages
        .lock()
        .await
        .push_back(json!({"markets": [market]}));

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);
    let instruments = client
        .request_instruments_by_params(GetGammaMarketsParams::default())
        .await
        .unwrap();

    assert_eq!(instruments.len(), 2);

    for instrument in &instruments {
        let InstrumentAny::BinaryOption(binary) = instrument else {
            panic!("Expected BinaryOption, was {instrument:?}");
        };

        let info = binary.info.as_ref().expect("info should be present");

        assert_eq!(info.get_bool("closed"), Some(closed));
    }
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_markets_stops_at_total_cap() {
    let state = TestServerState::default();
    let first = gamma_market_with_slug(
        "cap-market-a",
        "0xcondition_cap_market_a",
        ["97100000000000000001", "97100000000000000002"],
    );
    let second = gamma_market_with_slug(
        "cap-market-b",
        "0xcondition_cap_market_b",
        ["97200000000000000001", "97200000000000000002"],
    );
    state.gamma_markets_pages.lock().await.push_back(json!({
        "markets": [first, second],
        "next_cursor": "unused-market-cursor",
    }));
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_params(GetGammaMarketsParams {
            max_markets: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(instruments.len(), 2);
    assert_eq!(state.gamma_markets_query_log.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_markets_rejects_repeated_cursor() {
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "stuck-market",
        "0xcondition_stuck_market",
        ["97300000000000000001", "97300000000000000002"],
    );

    {
        let mut pages = state.gamma_markets_pages.lock().await;
        pages.push_back(json!({
            "markets": [market.clone()],
            "next_cursor": "stuck",
        }));
        pages.push_back(json!({
            "markets": [market],
            "next_cursor": "stuck",
        }));
    }

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let error = client
        .request_markets_by_params(GetGammaMarketsParams {
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Gamma market pagination repeated cursor \"stuck\""
    );
    assert_eq!(state.gamma_markets_query_log.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_markets_validates_progress_before_cap() {
    let state = TestServerState::default();
    let skipped = gamma_market_with_slug(
        "skipped-market",
        "0xcondition_skipped_market",
        ["97400000000000000001", "97400000000000000002"],
    );
    let retained = gamma_market_with_slug(
        "retained-market",
        "0xcondition_retained_market",
        ["97500000000000000001", "97500000000000000002"],
    );

    {
        let mut pages = state.gamma_markets_pages.lock().await;
        pages.push_back(json!({
            "markets": [skipped],
            "next_cursor": "stuck",
        }));
        pages.push_back(json!({
            "markets": [retained],
            "next_cursor": "stuck",
        }));
    }

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let error = client
        .request_markets_by_params(GetGammaMarketsParams {
            limit: Some(1),
            offset: Some(1),
            max_markets: Some(1),
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Gamma market pagination repeated cursor \"stuck\""
    );
    assert_eq!(state.gamma_markets_query_log.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_events_paginated_uses_next_cursor_and_500_limit() {
    let state = TestServerState::default();
    let market_a = gamma_market_with_slug(
        "event-page-a-market",
        "0xcondition_event_page_a",
        ["97000000000000000001", "97000000000000000002"],
    );
    let market_b = gamma_market_with_slug(
        "event-page-b-market",
        "0xcondition_event_page_b",
        ["98000000000000000001", "98000000000000000002"],
    );
    let market_c = gamma_market_with_slug(
        "event-page-c-market",
        "0xcondition_event_page_c",
        ["99000000000000000001", "99000000000000000002"],
    );

    {
        let mut pages = state.gamma_events_pages.lock().await;
        pages.push_back(json!({
            "events": [gamma_event_with_markets("event-page-a", &[market_a])],
            "next_cursor": "event-cursor-1",
        }));
        pages.push_back(json!({
            "events": [gamma_event_with_markets("event-page-b", &[market_b])],
            "next_cursor": "event-cursor-2",
        }));
        pages.push_back(json!({
            "events": [gamma_event_with_markets("event-page-c", &[market_c])],
        }));
    }

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_event_params(GetGammaEventsParams {
            limit: Some(1_000),
            offset: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();

    let log = state.gamma_events_query_log.lock().await;
    assert_eq!(log.len(), 3);
    assert_eq!(log[0].get("limit").map(String::as_str), Some("500"));
    assert!(!log[0].contains_key("after_cursor"));
    assert!(!log[0].contains_key("offset"));
    assert_eq!(
        log[1].get("after_cursor").map(String::as_str),
        Some("event-cursor-1")
    );
    assert_eq!(
        log[2].get("after_cursor").map(String::as_str),
        Some("event-cursor-2")
    );
    assert_eq!(instruments.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_events_stops_at_total_cap() {
    let state = TestServerState::default();
    let first_market = gamma_market_with_slug(
        "cap-event-market-a",
        "0xcondition_cap_event_a",
        ["98100000000000000001", "98100000000000000002"],
    );
    let second_market = gamma_market_with_slug(
        "cap-event-market-b",
        "0xcondition_cap_event_b",
        ["98200000000000000001", "98200000000000000002"],
    );
    state.gamma_events_pages.lock().await.push_back(json!({
        "events": [
            gamma_event_with_markets("cap-event-a", &[first_market]),
            gamma_event_with_markets("cap-event-b", &[second_market]),
        ],
        "next_cursor": "unused-event-cursor",
    }));
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let instruments = client
        .request_instruments_by_event_params(GetGammaEventsParams {
            max_events: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(instruments.len(), 2);
    assert_eq!(state.gamma_events_query_log.lock().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_fetch_gamma_events_rejects_repeated_cursor() {
    let state = TestServerState::default();
    let market = gamma_market_with_slug(
        "stuck-event-market",
        "0xcondition_stuck_event",
        ["98300000000000000001", "98300000000000000002"],
    );
    let event = gamma_event_with_markets("stuck-event", &[market]);

    {
        let mut pages = state.gamma_events_pages.lock().await;
        pages.push_back(json!({
            "events": [event.clone()],
            "next_cursor": "stuck",
        }));
        pages.push_back(json!({
            "events": [event],
            "next_cursor": "stuck",
        }));
    }

    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);

    let error = client
        .request_events_by_params(GetGammaEventsParams {
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Gamma event pagination repeated cursor \"stuck\""
    );
    assert_eq!(state.gamma_events_query_log.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_load_single_instrument_direct_fetch() {
    let state = TestServerState::default();

    let mut market = gamma_market_with_slug(
        "direct-load-market",
        "0xcondition_direct",
        ["95000000000000000001", "95000000000000000002"],
    );
    market["events"] = json!([{"id": "event-123"}]);
    let expected = market.clone();
    // Use generic gamma response - condition_ids query hits /markets
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    // InstrumentId format: "{condition_id}-{token_id}.POLYMARKET"
    let instrument_id = InstrumentId::from("0xcondition_direct-95000000000000000001.POLYMARKET");
    provider.load(&instrument_id, None).await.unwrap();

    let InstrumentAny::BinaryOption(instrument) = provider.store().find(&instrument_id).unwrap()
    else {
        unreachable!()
    };

    assert_eq!(instrument.event_id.map(|id| id.as_str()), Some("event-123"));
    assert_eq!(
        serde_json::from_str::<Value>(
            instrument
                .info
                .as_ref()
                .unwrap()
                .get_str("gamma_market")
                .unwrap()
        )
        .unwrap(),
        expected
    );
    // Direct fetch succeeded, so load_all was NOT called - store not initialized
    assert!(!provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_event_params_filter() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "evt-params-filter-market",
        "0xcondition_epf",
        ["96000000000000000001", "96000000000000000002"],
    );
    let event = gamma_event_with_markets("evt-params-filter", &[market]);
    *state.gamma_events_response.lock().await = Some(json!([event]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let filter = EventParamsFilter::new(GetGammaEventsParams {
        active: Some(true),
        featured: Some(true),
        ..Default::default()
    });

    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    provider.load_all(None).await.unwrap();

    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_search_filter() {
    let state = TestServerState::default();
    *state.gamma_search_response.lock().await = Some(load_json("search_response.json"));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let filter = SearchFilter::from_query("bitcoin");
    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    provider.load_all(None).await.unwrap();

    // No top-level markets, 1 event with 1 market (2 outcomes) = 2
    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_tag_filter() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "tag-filter-market",
        "0xcondition_tag",
        ["97000000000000000001", "97000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let filter = TagFilter::from_tag_id(1);
    let mut provider =
        PolymarketInstrumentProvider::with_filter(http_client, None, Arc::new(filter)).unwrap();

    provider.load_all(None).await.unwrap();

    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
#[tokio::test]
async fn test_load_filtered_deduplicates_overlapping_results() {
    let state = TestServerState::default();

    // Same market appears in both slug and query responses
    let market = gamma_market_with_slug(
        "dedup-market",
        "0xcondition_dedup",
        ["98000000000000000001", "98000000000000000002"],
    );
    state
        .gamma_slug_responses
        .lock()
        .await
        .insert("dedup-market".to_string(), json!([market.clone()]));
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    // Composite filter: market slug + query params both return the same market
    let slug_filter = MarketSlugFilter::from_slugs(vec!["dedup-market".to_string()]);

    let query_filter = GammaQueryFilter::new(GetGammaMarketsParams {
        active: Some(true),
        ..Default::default()
    });

    let mut provider = PolymarketInstrumentProvider::with_filters(
        http_client,
        None,
        vec![Arc::new(slug_filter), Arc::new(query_filter)],
    )
    .unwrap();

    provider.load_all(None).await.unwrap();

    // Should be 2 (Yes/No), not 4 (deduplication should remove duplicates)
    assert_eq!(provider.store().count(), 2);
}

#[rstest]
#[tokio::test]
async fn test_load_all_with_hashmap_filters() {
    let state = TestServerState::default();

    let market = gamma_market_with_slug(
        "hashmap-market",
        "0xcondition_hashmap",
        ["99000000000000000001", "99000000000000000002"],
    );
    *state.gamma_response.lock().await = Some(json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();

    let mut filters = HashMap::new();
    filters.insert("active".to_string(), "true".to_string());
    filters.insert("volume_num_min".to_string(), "1000".to_string());

    provider.load_all(Some(&filters)).await.unwrap();

    assert_eq!(provider.store().count(), 2);
    assert!(provider.store().is_initialized());
}

#[rstest]
fn test_build_gamma_params_from_hashmap() {
    let mut map = HashMap::new();
    map.insert("active".to_string(), "true".to_string());
    map.insert("closed".to_string(), "false".to_string());
    map.insert("volume_num_min".to_string(), "1000.5".to_string());
    map.insert("tag_id".to_string(), "123".to_string());
    map.insert("order".to_string(), "volume".to_string());
    map.insert("max_markets".to_string(), "50".to_string());

    let params = build_gamma_params_from_hashmap(&map).unwrap();

    assert_eq!(params.active, Some(true));
    assert_eq!(params.closed, Some(false));
    assert_eq!(params.volume_num_min, Some(dec!(1000.5)));
    assert_eq!(params.tag_id.as_deref(), Some(&[123][..]));
    assert_eq!(params.order.as_deref(), Some("volume"));
    assert_eq!(params.max_markets, Some(50));
}

#[rstest]
fn test_build_gamma_params_preserves_runtime_duplicates() {
    let map = HashMap::from([
        ("id".to_string(), "1,01".to_string()),
        ("slug".to_string(), " market-a,market-a ".to_string()),
    ]);

    let params = build_gamma_params_from_hashmap(&map).unwrap();

    assert_eq!(
        serde_json::to_value(params).unwrap(),
        json!({"id": [1, 1], "slug": ["market-a", "market-a"]}),
    );
}

#[rstest]
fn test_build_gamma_event_params_preserves_runtime_duplicates() {
    let map = HashMap::from([
        ("id".to_string(), "2,02".to_string()),
        (
            "created_by".to_string(),
            " creator-a,creator-a ".to_string(),
        ),
        ("exclude_tag_id".to_string(), "3,03".to_string()),
        ("series_id".to_string(), "4,04".to_string()),
        ("game_id".to_string(), "5,05".to_string()),
    ]);

    let params = build_gamma_event_params_from_hashmap(&map).unwrap();

    assert_eq!(
        serde_json::to_value(params).unwrap(),
        json!({
            "id": [2, 2],
            "created_by": ["creator-a", "creator-a"],
            "exclude_tag_id": [3, 3],
            "series_id": [4, 4],
            "game_id": [5, 5],
        }),
    );
}

#[rstest]
fn test_build_gamma_params_from_empty_hashmap() {
    let map = HashMap::new();
    let params = build_gamma_params_from_hashmap(&map).unwrap();

    assert!(params.active.is_none());
    assert!(params.closed.is_none());
    assert!(params.volume_num_min.is_none());
}

#[rstest]
fn test_build_gamma_params_preserves_is_active_compatibility() {
    let implied = build_gamma_params_from_hashmap(&HashMap::from([(
        "is_active".to_string(),
        "true".to_string(),
    )]))
    .unwrap();
    let disabled = build_gamma_params_from_hashmap(&HashMap::from([(
        "is_active".to_string(),
        "false".to_string(),
    )]))
    .unwrap();
    let overridden = build_gamma_params_from_hashmap(&HashMap::from([
        ("is_active".to_string(), "true".to_string()),
        ("active".to_string(), "false".to_string()),
        ("archived".to_string(), "true".to_string()),
        ("closed".to_string(), "true".to_string()),
    ]))
    .unwrap();

    assert_eq!(
        (implied.active, implied.archived, implied.closed),
        (Some(true), Some(false), Some(false))
    );
    assert_eq!(
        (disabled.active, disabled.archived, disabled.closed),
        (None, None, None)
    );
    assert_eq!(
        (overridden.active, overridden.archived, overridden.closed),
        (Some(false), Some(true), Some(true))
    );
}

#[rstest]
#[case("is_active", "true")]
#[case("active", "true")]
#[case("closed", "false")]
#[case("archived", "false")]
#[case("id", "1,2")]
#[case("limit", "250")]
#[case("offset", "7")]
#[case("order", "volume_num,liquidity_num")]
#[case("ascending", "false")]
#[case("slug", "market-a,market-b")]
#[case("clob_token_ids", "token-a,token-b")]
#[case("condition_ids", "condition-a,condition-b")]
#[case("question_ids", "question-a,question-b")]
#[case("market_maker_address", "0xabc,0xdef")]
#[case("liquidity_num_min", "1.25")]
#[case("liquidity_num_max", "2.50")]
#[case("volume_num_min", "3.75")]
#[case("volume_num_max", "4.00")]
#[case("start_date_min", "2026-01-01T00:00:00Z")]
#[case("start_date_max", "2026-02-01T00:00:00Z")]
#[case("end_date_min", "2026-03-01T00:00:00Z")]
#[case("end_date_max", "2026-04-01T00:00:00Z")]
#[case("tag_id", "10,20")]
#[case("related_tags", "true")]
#[case("tag_match", "all")]
#[case("decimalized", "true")]
#[case("cyom", "false")]
#[case("rfq_enabled", "true")]
#[case("uma_resolution_status", "resolved")]
#[case("game_id", "game-1")]
#[case("sports_market_types", "moneyline,spread")]
#[case("include_tag", "true")]
#[case("locale", "en")]
#[case("max_markets", "25")]
fn test_build_gamma_params_supports_filter_key(#[case] key: &str, #[case] value: &str) {
    let map = HashMap::from([(key.to_string(), value.to_string())]);

    let result = build_gamma_params_from_hashmap(&map);

    assert!(result.is_ok(), "{key} should be supported: {result:?}");
}

#[rstest]
#[case("active", "yes", "must be true or false")]
#[case("limit", "0", "between 1 and 100")]
#[case("limit", "many", "unsigned integer")]
#[case("offset", "-1", "unsigned integer")]
#[case("volume_num_min", "lots", "decimal number")]
#[case("start_date_min", "next week", "RFC 3339")]
#[case("start_date_min", "2026-01-01T00:00:00", "RFC 3339")]
#[case("id", "one", "unsigned integers")]
#[case("slug", "market-a,,market-b", "non-empty comma-separated")]
fn test_build_gamma_params_rejects_malformed_filter_value(
    #[case] key: &str,
    #[case] value: &str,
    #[case] expected: &str,
) {
    let map = HashMap::from([(key.to_string(), value.to_string())]);

    let err = build_gamma_params_from_hashmap(&map).unwrap_err();

    assert!(err.to_string().contains(expected), "{err}");
}

#[rstest]
fn test_build_gamma_params_rejects_unknown_key() {
    let map = HashMap::from([("unsupported_filter".to_string(), "true".to_string())]);

    let err = build_gamma_params_from_hashmap(&map).unwrap_err();

    assert!(
        err.to_string()
            .contains("Unknown Gamma market filter key 'unsupported_filter'")
    );
}

#[rstest]
#[case("is_active", "true")]
#[case("active", "true")]
#[case("closed", "false")]
#[case("archived", "false")]
#[case("id", "1,2")]
#[case("slug", "event-a,event-b")]
#[case("live", "true")]
#[case("featured", "false")]
#[case("cyom", "true")]
#[case("title_search", "election")]
#[case("liquidity_min", "1.25")]
#[case("liquidity_max", "2.50")]
#[case("volume_min", "3.75")]
#[case("volume_max", "4.00")]
#[case("start_date_min", "2026-01-01T00:00:00Z")]
#[case("start_date_max", "2026-02-01T00:00:00Z")]
#[case("end_date_min", "2026-03-01T00:00:00Z")]
#[case("end_date_max", "2026-04-01T00:00:00Z")]
#[case("start_time_min", "2026-01-01T01:00:00Z")]
#[case("start_time_max", "2026-02-01T01:00:00Z")]
#[case("tag_id", "10,20")]
#[case("tag_slug", "politics")]
#[case("exclude_tag_id", "30,40")]
#[case("related_tags", "true")]
#[case("tag_match", "all")]
#[case("series_id", "50,60")]
#[case("game_id", "70,80")]
#[case("event_date", "2026-05-01")]
#[case("event_week", "12")]
#[case("featured_order", "true")]
#[case("recurrence", "daily")]
#[case("created_by", "alice,bob")]
#[case("parent_event_id", "90")]
#[case("include_children", "true")]
#[case("partner_slug", "partner")]
#[case("include_chat", "true")]
#[case("include_template", "false")]
#[case("include_best_lines", "true")]
#[case("locale", "en")]
#[case("order", "volume")]
#[case("ascending", "false")]
#[case("limit", "500")]
#[case("offset", "7")]
#[case("max_events", "25")]
fn test_build_gamma_event_params_supports_filter_key(#[case] key: &str, #[case] value: &str) {
    let map = HashMap::from([(key.to_string(), value.to_string())]);

    let result = build_gamma_event_params_from_hashmap(&map);

    assert!(result.is_ok(), "{key} should be supported: {result:?}");
}

#[rstest]
#[case("active", "yes", "must be true or false")]
#[case("limit", "0", "between 1 and 500")]
#[case("event_week", "many", "unsigned integer")]
#[case("volume_min", "lots", "decimal number")]
#[case("event_date", "next week", "ISO 8601")]
#[case("id", "one", "unsigned integers")]
#[case("slug", "event-a,,event-b", "non-empty comma-separated")]
fn test_build_gamma_event_params_rejects_malformed_filter_value(
    #[case] key: &str,
    #[case] value: &str,
    #[case] expected: &str,
) {
    let map = HashMap::from([(key.to_string(), value.to_string())]);

    let error = build_gamma_event_params_from_hashmap(&map).unwrap_err();

    assert!(error.to_string().contains(expected), "{error}");
}

#[rstest]
fn test_build_gamma_event_params_rejects_unknown_key() {
    let map = HashMap::from([("unsupported_filter".to_string(), "true".to_string())]);

    let error = build_gamma_event_params_from_hashmap(&map).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("Unknown Gamma event filter key 'unsupported_filter'")
    );
}

#[rstest]
#[case("liquidity_num_min", "2", "liquidity_num_max", "1", "cannot exceed")]
#[case(
    "start_date_min",
    "2026-02-01T00:00:00Z",
    "start_date_max",
    "2026-01-01T00:00:00Z",
    "cannot exceed"
)]
fn test_build_gamma_params_rejects_invalid_bounds(
    #[case] first_key: &str,
    #[case] first_value: &str,
    #[case] second_key: &str,
    #[case] second_value: &str,
    #[case] expected: &str,
) {
    let map = HashMap::from([
        (first_key.to_string(), first_value.to_string()),
        (second_key.to_string(), second_value.to_string()),
    ]);

    let err = build_gamma_params_from_hashmap(&map).unwrap_err();

    assert!(err.to_string().contains(expected), "{err}");
}

#[rstest]
fn test_build_gamma_params_rejects_more_than_100_condition_ids() {
    let condition_ids = (0..101)
        .map(|index| format!("condition-{index}"))
        .collect::<Vec<_>>()
        .join(",");
    let map = HashMap::from([("condition_ids".to_string(), condition_ids)]);

    let err = build_gamma_params_from_hashmap(&map).unwrap_err();

    assert!(err.to_string().contains("at most 100 values"));
}

#[rstest]
#[tokio::test]
async fn test_gamma_market_filters_encode_exact_keyset_query() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let client = create_gamma_domain_client(&addr);
    let filters = HashMap::from([
        ("is_active".to_string(), "true".to_string()),
        ("id".to_string(), "1,2".to_string()),
        ("limit".to_string(), "250".to_string()),
        ("offset".to_string(), "7".to_string()),
        ("order".to_string(), "volume_num,liquidity_num".to_string()),
        ("ascending".to_string(), "false".to_string()),
        ("slug".to_string(), "market-a,market-b".to_string()),
        ("clob_token_ids".to_string(), "token-a,token-b".to_string()),
        (
            "condition_ids".to_string(),
            "condition-a,condition-b".to_string(),
        ),
        (
            "question_ids".to_string(),
            "question-a,question-b".to_string(),
        ),
        (
            "market_maker_address".to_string(),
            "0xabc,0xdef".to_string(),
        ),
        ("liquidity_num_min".to_string(), "1.25".to_string()),
        ("liquidity_num_max".to_string(), "2.50".to_string()),
        ("volume_num_min".to_string(), "3.75".to_string()),
        ("volume_num_max".to_string(), "4.00".to_string()),
        (
            "start_date_min".to_string(),
            "2026-01-01T00:00:00Z".to_string(),
        ),
        (
            "start_date_max".to_string(),
            "2026-02-01T00:00:00Z".to_string(),
        ),
        (
            "end_date_min".to_string(),
            "2026-03-01T00:00:00Z".to_string(),
        ),
        (
            "end_date_max".to_string(),
            "2026-04-01T00:00:00Z".to_string(),
        ),
        ("tag_id".to_string(), "10,20".to_string()),
        ("related_tags".to_string(), "true".to_string()),
        ("tag_match".to_string(), "all".to_string()),
        ("decimalized".to_string(), "true".to_string()),
        ("cyom".to_string(), "false".to_string()),
        ("rfq_enabled".to_string(), "true".to_string()),
        ("uma_resolution_status".to_string(), "resolved".to_string()),
        ("game_id".to_string(), "game-1".to_string()),
        (
            "sports_market_types".to_string(),
            "moneyline,spread".to_string(),
        ),
        ("include_tag".to_string(), "true".to_string()),
        ("locale".to_string(), "en".to_string()),
        ("max_markets".to_string(), "25".to_string()),
    ]);
    let params = build_gamma_params_from_hashmap(&filters).unwrap();

    client.request_instruments_by_params(params).await.unwrap();

    let log = state.gamma_markets_query_pair_log.lock().await;
    let mut actual = log[0].clone();
    actual.sort();
    let mut expected = vec![
        ("active".to_string(), "true".to_string()),
        ("archived".to_string(), "false".to_string()),
        ("ascending".to_string(), "false".to_string()),
        ("closed".to_string(), "false".to_string()),
        ("clob_token_ids".to_string(), "token-a".to_string()),
        ("clob_token_ids".to_string(), "token-b".to_string()),
        ("condition_ids".to_string(), "condition-a".to_string()),
        ("condition_ids".to_string(), "condition-b".to_string()),
        ("cyom".to_string(), "false".to_string()),
        ("decimalized".to_string(), "true".to_string()),
        (
            "end_date_max".to_string(),
            "2026-04-01T00:00:00Z".to_string(),
        ),
        (
            "end_date_min".to_string(),
            "2026-03-01T00:00:00Z".to_string(),
        ),
        ("game_id".to_string(), "game-1".to_string()),
        ("id".to_string(), "1".to_string()),
        ("id".to_string(), "2".to_string()),
        ("include_tag".to_string(), "true".to_string()),
        ("limit".to_string(), "100".to_string()),
        ("liquidity_num_max".to_string(), "2.50".to_string()),
        ("liquidity_num_min".to_string(), "1.25".to_string()),
        ("locale".to_string(), "en".to_string()),
        ("market_maker_address".to_string(), "0xabc".to_string()),
        ("market_maker_address".to_string(), "0xdef".to_string()),
        ("order".to_string(), "volume_num,liquidity_num".to_string()),
        ("question_ids".to_string(), "question-a".to_string()),
        ("question_ids".to_string(), "question-b".to_string()),
        ("related_tags".to_string(), "true".to_string()),
        ("rfq_enabled".to_string(), "true".to_string()),
        ("slug".to_string(), "market-a".to_string()),
        ("slug".to_string(), "market-b".to_string()),
        ("sports_market_types".to_string(), "moneyline".to_string()),
        ("sports_market_types".to_string(), "spread".to_string()),
        (
            "start_date_max".to_string(),
            "2026-02-01T00:00:00Z".to_string(),
        ),
        (
            "start_date_min".to_string(),
            "2026-01-01T00:00:00Z".to_string(),
        ),
        ("tag_id".to_string(), "10".to_string()),
        ("tag_id".to_string(), "20".to_string()),
        ("tag_match".to_string(), "all".to_string()),
        ("uma_resolution_status".to_string(), "resolved".to_string()),
        ("volume_num_max".to_string(), "4.00".to_string()),
        ("volume_num_min".to_string(), "3.75".to_string()),
    ];
    expected.sort();

    assert_eq!(actual, expected);
    assert!(!actual.iter().any(|(key, _)| key == "offset"));
    assert!(!actual.iter().any(|(key, _)| key == "max_markets"));
}

#[rstest]
#[tokio::test]
async fn test_invalid_gamma_filter_fails_before_http_request() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();
    let filters = HashMap::from([("unsupported_filter".to_string(), "true".to_string())]);

    let err = provider.load_all(Some(&filters)).await.unwrap_err();

    assert!(err.to_string().contains("Unknown Gamma market filter key"));
    assert!(state.gamma_markets_query_pair_log.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_get_order_optional_empty_body_returns_none() {
    let state = TestServerState::default();
    // single_order_response is None → handler returns empty 200
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let result = client.get_order_optional("test-order-id").await.unwrap();
    assert!(result.is_none());
}

#[rstest]
#[tokio::test]
async fn test_get_order_optional_null_body_returns_none() {
    let state = TestServerState::default();
    // Store literal JSON null
    *state.single_order_response.lock().await = Some(json!(null));
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let result = client.get_order_optional("test-order-id").await.unwrap();
    assert!(result.is_none());
}

#[rstest]
#[tokio::test]
async fn test_get_order_optional_whitespace_padded_null_body_returns_none() {
    let state = TestServerState::default();
    *state.single_order_raw_response.lock().await = Some(" \nnull\t".to_string());
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let result = client.get_order_optional("test-order-id").await.unwrap();
    assert!(result.is_none());
}

#[rstest]
#[tokio::test]
async fn test_get_order_optional_valid_json_returns_some() {
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(load_json("http_open_order.json"));
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let result = client.get_order_optional("test-order-id").await.unwrap();
    assert!(result.is_some());
}

#[rstest]
#[tokio::test]
async fn test_get_order_empty_body_returns_error() {
    let state = TestServerState::default();
    // single_order_response is None → handler returns empty 200
    let addr = start_mock_server(state.clone()).await;
    let client = create_clob_client(&addr);

    let result = client.get_order("test-order-id").await;
    assert!(result.is_err());
}

fn make_data_api_trade(asset: &str, price: f64, timestamp: i64, tx_suffix: &str) -> Value {
    json!({
        "token_id": asset,
        "condition_id": "0xcondition_test",
        "side": "BUY",
        "price": price,
        "size": 10.0,
        "timestamp": timestamp,
        "transaction_hash": format!("0x{tx_suffix:0>66}")
    })
}

fn make_data_api_position(index: usize) -> Value {
    json!({
        "token_id": index.to_string(),
        "condition_id": format!("0xcondition{index:064x}"),
        "current_size": 1.0,
        "avg_price": 0.5
    })
}

// Serves the v2 cursor contract: `cursor` names the page to serve (as an
// opaque index) and `next_cursor` is null only on the last page.
fn data_api_page(data: &Value, page_index: usize, page_count: usize) -> Value {
    let next_cursor = if page_index + 1 < page_count {
        Some((page_index + 1).to_string())
    } else {
        None
    };

    json!({
        "data": data,
        "pagination": {
            "limit": 500,
            "offset": 0,
            "has_more": next_cursor.is_some(),
            "next_cursor": next_cursor,
        },
    })
}

#[rstest]
#[tokio::test]
async fn test_get_positions_paginates_distinct_pages_with_cursor() {
    let state = TestServerState::default();
    let first = Value::Array((0..100).map(make_data_api_position).collect());
    let second = Value::Array((100..200).map(make_data_api_position).collect());
    let terminal = Value::Array(vec![make_data_api_position(200)]);
    state
        .data_api_position_pages
        .lock()
        .await
        .extend([first, second, terminal]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let positions = client.get_positions(TEST_ADDRESS).await.unwrap();
    let queries = state.data_api_position_query_log.lock().await;

    assert_eq!(positions.len(), 201);
    assert_eq!(queries.len(), 3);
    assert!(!queries[0].contains_key("cursor"));
    assert_eq!(queries[1].get("cursor").map(String::as_str), Some("1"));
    assert_eq!(queries[2].get("cursor").map(String::as_str), Some("2"));

    // The v2 positions cursor binds status/sort/direction but re-sending the
    // same filters alongside it is required behavior, not an error.
    for query in queries.iter() {
        assert_eq!(query.get("user").map(String::as_str), Some(TEST_ADDRESS));
        assert_eq!(query.get("filter_type").map(String::as_str), Some("TOKENS"));
        assert_eq!(query.get("filter_amount").map(String::as_str), Some("0"));
        assert_eq!(query.get("sort_by").map(String::as_str), Some("TOKENS"));
        assert_eq!(
            query.get("sort_direction").map(String::as_str),
            Some("DESC")
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_get_positions_continues_after_short_page_when_has_more() {
    let state = TestServerState::default();
    state.data_api_position_pages.lock().await.extend([
        Value::Array(vec![make_data_api_position(0)]),
        Value::Array(vec![make_data_api_position(1)]),
    ]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let positions = client.get_positions(TEST_ADDRESS).await.unwrap();
    let queries = state.data_api_position_query_log.lock().await;

    // A short page never ends a v2 walk; only a null next_cursor does.
    assert_eq!(positions.len(), 2);
    assert_eq!(queries.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_data_api_http_error_preserves_status_and_clean_reason() {
    let state = TestServerState::default();
    *state.data_api_error_response.lock().await = Some((
        StatusCode::NOT_FOUND,
        json!({"errorMsg": "Data API market not found"}),
    ));

    let addr = start_mock_server(state).await;
    let client = create_data_api_client(&addr);

    let error = client.get_trades("0xmissing", Some(10)).await.unwrap_err();

    assert!(matches!(
        &error,
        Error::Http {
            status: 404,
            message,
            ..
        } if message == "Data API market not found"
    ));
    assert!(!error.is_retryable());
    assert!(!error.is_submit_outcome_unknown());
    assert_eq!(error.strategy_reason(), "Data API market not found");
}

#[rstest]
#[tokio::test]
async fn test_request_trades_paginates_multiple_pages() {
    let state = TestServerState::default();
    let token = "token_aaa";
    let condition_id = "0xcondition_test";

    let mut newest = Vec::new();
    for i in 0..8_u32 {
        newest.push(make_data_api_trade(
            token,
            0.50 + (i as f64) * 0.01,
            1_710_000_008 - i as i64,
            &format!("aaa{i}"),
        ));
    }

    let oldest = (0..4_u32)
        .map(|i| {
            make_data_api_trade(
                token,
                0.40,
                1_710_000_000 - i as i64,
                &format!("aaa_old{i}"),
            )
        })
        .collect::<Vec<_>>();

    state
        .data_api_trade_pages
        .lock()
        .await
        .extend([Value::Array(newest), Value::Array(oldest)]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_aaa.POLYMARKET"),
            condition_id,
            token,
            2,
            2,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    assert_eq!(ticks.len(), 12);
    assert_eq!(queries.len(), 2);
    assert!(!queries[0].contains_key("cursor"));
    assert_eq!(queries[1].get("cursor").map(String::as_str), Some("1"));

    for query in queries.iter() {
        assert_eq!(
            query.get("condition").map(String::as_str),
            Some(condition_id)
        );
    }

    for i in 1..ticks.len() {
        assert!(ticks[i - 1].ts_event <= ticks[i].ts_event);
    }
}

#[rstest]
#[tokio::test]
async fn test_request_trades_rejects_repeated_cursor() {
    let state = TestServerState::default();
    let token = "token_repeat_cursor";
    let first = serde_json::to_string(&data_api_page(
        &json!([make_data_api_trade(token, 0.50, 1_710_000_000, "repeat-a")]),
        0,
        2,
    ))
    .unwrap();
    let second = serde_json::to_string(&data_api_page(
        &json!([make_data_api_trade(token, 0.50, 1_709_999_999, "repeat-b")]),
        1,
        3,
    ))
    .unwrap();
    // Re-serve cursor "1" instead of advancing, forcing a cursor cycle.
    let second = second.replace("\"next_cursor\":\"2\"", "\"next_cursor\":\"1\"");
    state
        .data_api_trade_raw_responses
        .lock()
        .await
        .extend([first, second]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let error = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_repeat_cursor.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "/v2/trades pagination repeated cursor \"1\""
    );
    assert_eq!(state.data_api_trade_query_log.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_rejects_trade_outside_requested_condition() {
    let state = TestServerState::default();
    let token = "token_wrong_condition";
    let mut trade = make_data_api_trade(token, 0.50, 1_710_000_000, "wrong-condition");
    trade["condition_id"] = json!("0xother_condition");
    state
        .data_api_trade_pages
        .lock()
        .await
        .push_back(json!([trade]));

    let addr = start_mock_server(state).await;
    let client = create_data_api_client(&addr);

    let error = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_wrong_condition.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Polymarket Data API returned trade for condition 0xother_condition while requesting 0xcondition_test"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_trades_accepts_equivalent_condition_id_hex_case() {
    let state = TestServerState::default();
    let token = "token_condition_case";
    let condition_id = format!("0x{}", "ab".repeat(32));
    let mut trade = make_data_api_trade(token, 0.50, 1_710_000_000, "condition-case");
    trade["condition_id"] = json!(condition_id.to_ascii_uppercase());
    state
        .data_api_trade_pages
        .lock()
        .await
        .push_back(json!([trade]));

    let addr = start_mock_server(state).await;
    let client = create_data_api_client(&addr);
    let instrument_id = InstrumentId::from(format!("{condition_id}-{token}.POLYMARKET"));

    let ticks = client
        .request_trades(instrument_id, &condition_id, token, 2, 2, None, None, None)
        .await
        .unwrap();

    assert_eq!(ticks.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_limit_truncation() {
    let state = TestServerState::default();
    let token = "token_bbb";
    let condition_id = "0xcondition_test";

    state.data_api_trade_pages.lock().await.extend([json!([
        make_data_api_trade(token, 0.60, 1_710_000_003, "bbb3"),
        make_data_api_trade(token, 0.59, 1_710_000_002, "bbb2"),
        make_data_api_trade(token, 0.58, 1_710_000_001, "bbb1"),
    ])]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_bbb.POLYMARKET"),
            condition_id,
            token,
            2,
            2,
            None,
            None,
            Some(3),
        )
        .await
        .unwrap();

    assert_eq!(ticks.len(), 3);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_latest_limit_stops_after_enough_matching_trades() {
    let state = TestServerState::default();
    let token = "token_latest";
    let trades = (0..500)
        .map(|index| {
            let asset = if index % 2 == 0 { token } else { "other_token" };
            make_data_api_trade(
                asset,
                0.50,
                1_710_001_000 - index as i64,
                &format!("latest{index}"),
            )
        })
        .collect::<Vec<_>>();

    state
        .data_api_trade_pages
        .lock()
        .await
        .extend([Value::Array(trades), json!([])]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_latest.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            None,
            None,
            Some(3),
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    assert_eq!(ticks.len(), 3);
    assert_eq!(queries.len(), 1);
    assert_eq!(ticks[0].ts_event.as_u64() / 1_000_000_000, 1_710_000_996);
    assert_eq!(ticks[2].ts_event.as_u64() / 1_000_000_000, 1_710_001_000);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_end_limit_counts_exact_boundary() {
    let state = TestServerState::default();
    let token = "token_end";
    let boundary_trades = (0..500)
        .map(|index| make_data_api_trade(token, 0.50, 1_710_001_000, &format!("boundary{index}")))
        .collect::<Vec<_>>();
    state.data_api_trade_pages.lock().await.extend([
        Value::Array(boundary_trades),
        json!([make_data_api_trade(token, 0.49, 1_710_000_999, "before")]),
    ]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_end.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            None,
            Some(nautilus_core::UnixNanos::from(
                1_710_001_000_000_000_000_u64,
            )),
            Some(2),
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    assert_eq!(ticks.len(), 2);
    assert_eq!(queries.len(), 1);
    assert_eq!(ticks[0].ts_event.as_u64() / 1_000_000_000, 1_710_001_000);
    assert_eq!(ticks[1].ts_event.as_u64() / 1_000_000_000, 1_710_001_000);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_single_page_partial() {
    let state = TestServerState::default();
    let token = "token_ccc";
    let condition_id = "0xcondition_test";

    state
        .data_api_trade_pages
        .lock()
        .await
        .extend([json!([make_data_api_trade(
            token,
            0.70,
            1_710_000_001,
            "ccc1"
        ),])]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_ccc.POLYMARKET"),
            condition_id,
            token,
            2,
            2,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(ticks.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_empty_response() {
    let state = TestServerState::default();
    // No pages enqueued → handler returns empty array
    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_ddd.POLYMARKET"),
            "0xcondition_test",
            "token_ddd",
            2,
            2,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert!(ticks.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_request_trades_honors_start_end_and_limit_after_token_filtering() {
    let state = TestServerState::default();
    let token = "token_window";
    state.data_api_trade_pages.lock().await.extend([json!([
        make_data_api_trade(token, 0.55, 1_710_000_005, "window5"),
        make_data_api_trade("other_token", 0.54, 1_710_000_004, "other4"),
        make_data_api_trade(token, 0.53, 1_710_000_004, "window4"),
        make_data_api_trade(token, 0.52, 1_710_000_003, "window3"),
        make_data_api_trade(token, 0.51, 1_710_000_002, "window2"),
        make_data_api_trade(token, 0.50, 1_710_000_001, "window1"),
    ])]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);
    let start = nautilus_core::UnixNanos::from(1_710_000_002_000_000_000_u64);
    let end = nautilus_core::UnixNanos::from(1_710_000_004_999_999_999_u64);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_window.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            Some(start),
            Some(end),
            Some(2),
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    assert_eq!(ticks.len(), 2);
    assert_eq!(ticks[0].ts_event.as_u64() / 1_000_000_000, 1_710_000_002);
    assert_eq!(ticks[1].ts_event.as_u64() / 1_000_000_000, 1_710_000_003);
    assert_eq!(queries.len(), 1);
    // The v2 condition feed ignores start/end bounds, so the window is
    // filtered locally rather than sent on the wire.
    assert!(!queries[0].contains_key("start"));
    assert!(!queries[0].contains_key("end"));
    assert_eq!(
        queries[0].get("condition").map(String::as_str),
        Some("0xcondition_test")
    );
    assert_eq!(queries[0].get("limit").map(String::as_str), Some("1000"));
}

#[rstest]
#[tokio::test]
async fn test_request_trades_caps_unbounded_walk() {
    let state = TestServerState::default();
    let token = "token_unbounded";
    let row = make_data_api_trade(token, 0.50, 1_710_000_000, "unbounded");
    // Twelve queued pages: without a caller bound the walk must stop at the
    // 10,000-row cap with pages still available to fetch.
    let pages = (0..12).map(|_| Value::Array(vec![row.clone(); 1000]));
    state.data_api_trade_pages.lock().await.extend(pages);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_unbounded.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    assert_eq!(queries.len(), 10);
    assert_eq!(
        queries
            .last()
            .and_then(|query| query.get("cursor"))
            .map(String::as_str),
        Some("9"),
    );
    assert_eq!(ticks.len(), 10_000);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_cap_counts_window_rows_for_end_only_walk() {
    let state = TestServerState::default();
    let token = "token_end_only";
    // Newest-first feed with eleven out-of-window pages above `end`, then
    // in-window pages: a raw-row cap would abort before the window and
    // return nothing, the window-matching cap reaches it.
    let end = 1_710_000_000_i64;

    let newer_page = |page: usize| {
        (0..1000)
            .map(|index| {
                make_data_api_trade(
                    token,
                    0.50,
                    end + 11_000 - (page * 1000) as i64 - index as i64,
                    &format!("end-only-new-{page}-{index}"),
                )
            })
            .collect::<Vec<_>>()
    };

    let window_page = |page: usize| {
        (0..1000)
            .map(|index| {
                make_data_api_trade(
                    token,
                    0.50,
                    end - (page * 1000) as i64 - index as i64,
                    &format!("end-only-win-{page}-{index}"),
                )
            })
            .collect::<Vec<_>>()
    };

    let pages = (0..11)
        .map(newer_page)
        .chain((0..12).map(window_page))
        .map(Value::Array);
    state.data_api_trade_pages.lock().await.extend(pages);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_end_only.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            None,
            Some(nautilus_core::UnixNanos::from((end as u64) * 1_000_000_000)),
            None,
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    // Eleven newer pages plus ten in-window pages reach the 10,000-row cap
    // with two pages still unfetched.
    assert_eq!(queries.len(), 21);
    assert_eq!(ticks.len(), 10_000);
    assert!(
        ticks
            .iter()
            .all(|tick| tick.ts_event.as_u64() / 1_000_000_000 <= end as u64)
    );
}

#[rstest]
#[tokio::test]
async fn test_request_trades_start_bound_stops_when_whole_page_precedes_start() {
    let state = TestServerState::default();
    let token = "token_start_stop";

    let newest = (0..5)
        .map(|index| {
            make_data_api_trade(
                token,
                0.50,
                1_710_000_010 - index as i64,
                &format!("start-stop-new{index}"),
            )
        })
        .collect::<Vec<_>>();

    // Straddles the start bound: 1_710_000_005 is retained, the rest precede it.
    let straddling = (0..3)
        .map(|index| {
            make_data_api_trade(
                token,
                0.50,
                1_710_000_005 - index as i64,
                &format!("start-stop-mid{index}"),
            )
        })
        .collect::<Vec<_>>();

    let oldest = (0..5)
        .map(|index| {
            make_data_api_trade(
                token,
                0.50,
                1_710_000_002 - index as i64,
                &format!("start-stop-old{index}"),
            )
        })
        .collect::<Vec<_>>();

    // A trailing page proves the walk stopped on the all-older page rather
    // than on a terminal cursor.
    let trailing = (0..5)
        .map(|index| {
            make_data_api_trade(
                token,
                0.50,
                1_709_999_000 - index as i64,
                &format!("start-stop-trailing{index}"),
            )
        })
        .collect::<Vec<_>>();

    state.data_api_trade_pages.lock().await.extend([
        Value::Array(newest),
        Value::Array(straddling),
        Value::Array(oldest),
        // A trailing page proves the walk stopped on the all-older page
        // rather than on a terminal cursor.
        Value::Array(trailing),
    ]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_start_stop.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            Some(nautilus_core::UnixNanos::from(
                1_710_000_005_000_000_000_u64,
            )),
            None,
            None,
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    // The second page straddles the start bound, so the walk continues; the
    // third page lies entirely before start and ends it.
    assert_eq!(queries.len(), 3);
    let ticks_secs: Vec<u64> = ticks
        .iter()
        .map(|tick| tick.ts_event.as_u64() / 1_000_000_000)
        .collect();
    assert_eq!(
        ticks_secs,
        vec![
            1_710_000_005,
            1_710_000_006,
            1_710_000_007,
            1_710_000_008,
            1_710_000_009,
            1_710_000_010
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_request_trades_start_bound_returns_complete_results_across_pages() {
    let state = TestServerState::default();
    let token = "token_start_complete";

    // Newest-first pages spanning the start bound, plus an all-older tail.
    let page = |ts_start: i64, count: i64| {
        (0..count)
            .map(|index| {
                make_data_api_trade(
                    token,
                    0.50,
                    ts_start - index,
                    &format!("complete-{ts_start}-{index}"),
                )
            })
            .collect::<Vec<_>>()
    };

    state.data_api_trade_pages.lock().await.extend([
        Value::Array(page(1_710_000_020, 10)),
        Value::Array(page(1_710_000_010, 10)),
        Value::Array(page(1_709_999_990, 10)),
        // Trailing page: the walk must stop on the all-older third page,
        // not on a terminal cursor.
        Value::Array(page(1_709_999_980, 10)),
    ]);

    let addr = start_mock_server(state.clone()).await;
    let client = create_data_api_client(&addr);

    let ticks = client
        .request_trades(
            InstrumentId::from("0xcondition_test-token_start_complete.POLYMARKET"),
            "0xcondition_test",
            token,
            2,
            2,
            Some(nautilus_core::UnixNanos::from(
                1_710_000_005_000_000_000_u64,
            )),
            None,
            Some(100),
        )
        .await
        .unwrap();
    let queries = state.data_api_trade_query_log.lock().await;

    // The old offset contract bailed with "cannot guarantee complete
    // start-anchored results" past its ceiling; the cursor contract walks
    // every page until it passes the bound.
    assert_eq!(queries.len(), 3);
    assert_eq!(ticks.len(), 16);
    assert_eq!(ticks[0].ts_event.as_u64() / 1_000_000_000, 1_710_000_005);
    assert_eq!(
        ticks[ticks.len() - 1].ts_event.as_u64() / 1_000_000_000,
        1_710_000_020
    );

    for i in 1..ticks.len() {
        assert!(ticks[i - 1].ts_event <= ticks[i].ts_event);
    }
}

#[rstest]
#[tokio::test]
async fn test_configured_fetch_rejects_duplicate_config_before_request() {
    let addr = "127.0.0.1:1".parse().unwrap();
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        series_ids: Some(vec![10684, 10684]),
        ..Default::default()
    };

    let error =
        nautilus_polymarket::providers::fetch_configured_instruments(&http_client, &config, &[])
            .await
            .unwrap_err();

    assert_eq!(
        error.downcast_ref::<ConfigError>(),
        Some(&ConfigError::duplicate("series_ids", None))
    );
}

#[rstest]
#[tokio::test]
async fn provider_combines_explicit_and_generated_event_slugs(
    #[values(false, true)] refresh: bool,
) {
    let state = TestServerState::default();
    let explicit_market = gamma_market_with_slug(
        "explicit-market",
        "0xcondition_explicit",
        ["71000000000000000001", "71000000000000000002"],
    );
    let generated_market = gamma_market_with_slug(
        "generated-market",
        "0xcondition_generated",
        ["72000000000000000001", "72000000000000000002"],
    );
    let explicit_event = gamma_event_with_markets("explicit-event", &[explicit_market]);
    let generated_event = gamma_event_with_markets("generated-event", &[generated_market]);
    state
        .gamma_event_slug_responses
        .lock()
        .await
        .insert("explicit-event".to_string(), json!([explicit_event]));
    *state.gamma_events_response.lock().await = Some(json!([generated_event]));
    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);

    let config = PolymarketInstrumentProviderConfig {
        event_slugs: Some(vec!["explicit-event".to_string()]),
        event_slug_builder: Some(PolymarketUpDownEventSlugConfig {
            periods: 1,
            ..Default::default()
        }),
        ..Default::default()
    };

    let instruments = if refresh {
        nautilus_polymarket::providers::fetch_configured_instruments(&http_client, &config, &[])
            .await
            .unwrap()
    } else {
        let mut provider = PolymarketInstrumentProvider::new(http_client, Some(config)).unwrap();
        provider.initialize(false).await.unwrap();
        provider.store().list_all().into_iter().cloned().collect()
    };

    let mut token_ids: Vec<_> = instruments
        .iter()
        .map(|instrument| instrument.raw_symbol().to_string())
        .collect();
    token_ids.sort();
    assert_eq!(
        token_ids,
        [
            "71000000000000000001",
            "71000000000000000002",
            "72000000000000000001",
            "72000000000000000002"
        ]
    );
    let queries = state.gamma_events_query_pair_log.lock().await;
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries
            .iter()
            .filter(|pairs| pairs
                .iter()
                .any(|(key, value)| key == "slug" && value == "explicit-event"))
            .count(),
        1
    );
    assert_eq!(
        queries
            .iter()
            .filter(|pairs| pairs
                .iter()
                .any(|(key, value)| key == "slug" && value.starts_with("btc-updown-5m-")))
            .count(),
        1
    );
}

#[rstest]
#[tokio::test]
async fn provider_load_ids_rejects_invalid_id_before_http() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let http_client = create_gamma_domain_client(&addr);
    let mut provider = PolymarketInstrumentProvider::new(http_client, None).unwrap();
    let invalid = InstrumentId::from("12345.POLYMARKET");
    let error = provider
        .load_ids(&[invalid], None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Invalid Polymarket instrument ID 12345.POLYMARKET"));
    assert_eq!(provider.store().count(), 0);
    assert!(state.gamma_markets_query_log.lock().await.is_empty());
}

mod auth {
    use std::sync::Arc;

    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, Method as AxumMethod, StatusCode, Uri},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_polymarket::{
        common::credential::EvmPrivateKey,
        http::{
            auth::{ApiCredentials, create_or_derive_api_key, derive_api_key},
            error::Error,
        },
        signing::eip712::sign_clob_auth,
    };
    use rstest::rstest;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::Mutex,
        task::JoinHandle,
    };

    const TEST_PRIVATE_KEY: &str =
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const TEST_ADDRESS: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
    const API_CREDENTIALS_RESPONSE: &str =
        include_str!("../../test_data/http_api_credentials.json");
    const ERROR_RESPONSE: &str = include_str!("../../test_data/http_order_response_error_500.json");
    const WRONG_SCHEMA_RESPONSE: &str = include_str!("../../test_data/http_empty_page.json");

    type RequestLog = Arc<Mutex<Vec<RecordedRequest>>>;

    #[derive(Clone, Copy)]
    struct TestResponse {
        status: StatusCode,
        body: &'static str,
    }

    #[derive(Clone)]
    struct TestServerState {
        create_response: TestResponse,
        derive_response: TestResponse,
        requests: RequestLog,
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: AxumMethod,
        path: String,
        headers: HeaderMap,
    }

    #[rstest]
    #[tokio::test]
    async fn test_create_or_derive_api_key_returns_created_credentials_without_fallback() {
        let (base_url, requests, server) = start_test_server(
            TestResponse {
                status: StatusCode::OK,
                body: API_CREDENTIALS_RESPONSE,
            },
            TestResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                body: ERROR_RESPONSE,
            },
        )
        .await;

        let private_key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();
        let timestamp_before = unix_seconds();

        let credentials = create_or_derive_api_key(&private_key, 7, Some(&base_url))
            .await
            .unwrap();
        let timestamp_after = unix_seconds();

        let requests = requests.lock().await;
        assert_credentials(&credentials);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, AxumMethod::POST);
        assert_eq!(requests[0].path, "/auth/api-key");
        assert_l1_headers(
            &requests[0].headers,
            &private_key,
            7,
            timestamp_before,
            timestamp_after,
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_derive_api_key_sends_l1_get_and_decodes_credentials() {
        let (base_url, requests, server) = start_test_server(
            TestResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                body: ERROR_RESPONSE,
            },
            TestResponse {
                status: StatusCode::OK,
                body: API_CREDENTIALS_RESPONSE,
            },
        )
        .await;

        let private_key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();
        let timestamp_before = unix_seconds();

        let credentials = derive_api_key(&private_key, 11, Some(&base_url))
            .await
            .unwrap();
        let timestamp_after = unix_seconds();

        let requests = requests.lock().await;
        assert_credentials(&credentials);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, AxumMethod::GET);
        assert_eq!(requests[0].path, "/auth/derive-api-key");
        assert_l1_headers(
            &requests[0].headers,
            &private_key,
            11,
            timestamp_before,
            timestamp_after,
        );
        server.abort();
    }

    #[rstest]
    #[case(StatusCode::CONFLICT)]
    #[case(StatusCode::TOO_MANY_REQUESTS)]
    #[tokio::test]
    async fn test_create_or_derive_api_key_falls_back_after_http_error(
        #[case] create_status: StatusCode,
    ) {
        let (base_url, requests, server) = start_test_server(
            TestResponse {
                status: create_status,
                body: ERROR_RESPONSE,
            },
            TestResponse {
                status: StatusCode::OK,
                body: API_CREDENTIALS_RESPONSE,
            },
        )
        .await;

        let private_key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();
        let timestamp_before = unix_seconds();

        let credentials = create_or_derive_api_key(&private_key, 13, Some(&base_url))
            .await
            .unwrap();
        let timestamp_after = unix_seconds();

        let requests = requests.lock().await;
        assert_credentials(&credentials);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, AxumMethod::POST);
        assert_eq!(requests[0].path, "/auth/api-key");
        assert_eq!(requests[1].method, AxumMethod::GET);
        assert_eq!(requests[1].path, "/auth/derive-api-key");
        assert_l1_headers(
            &requests[0].headers,
            &private_key,
            13,
            timestamp_before,
            timestamp_after,
        );
        assert_l1_headers(
            &requests[1].headers,
            &private_key,
            13,
            timestamp_before,
            timestamp_after,
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_create_or_derive_api_key_does_not_fall_back_after_decode_error() {
        let (base_url, requests, server) = start_test_server(
            TestResponse {
                status: StatusCode::OK,
                body: WRONG_SCHEMA_RESPONSE,
            },
            TestResponse {
                status: StatusCode::OK,
                body: API_CREDENTIALS_RESPONSE,
            },
        )
        .await;

        let private_key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();
        let timestamp_before = unix_seconds();

        let error = create_or_derive_api_key(&private_key, 17, Some(&base_url))
            .await
            .unwrap_err();
        let timestamp_after = unix_seconds();

        let requests = requests.lock().await;
        assert!(matches!(error, Error::Serde(_)));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, AxumMethod::POST);
        assert_eq!(requests[0].path, "/auth/api-key");
        assert_l1_headers(
            &requests[0].headers,
            &private_key,
            17,
            timestamp_before,
            timestamp_after,
        );
        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_create_or_derive_api_key_does_not_fall_back_after_transport_error() {
        let (base_url, requests, server) = start_connection_drop_server().await;
        let private_key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();

        let error = create_or_derive_api_key(&private_key, 19, Some(&base_url))
            .await
            .unwrap_err();

        let requests = requests.lock().await;
        assert!(matches!(error, Error::Transport(_)));
        assert_eq!(requests.as_slice(), ["POST /auth/api-key HTTP/1.1"]);
        server.abort();
    }

    async fn start_test_server(
        create_response: TestResponse,
        derive_response: TestResponse,
    ) -> (String, RequestLog, JoinHandle<()>) {
        let requests = Arc::new(Mutex::new(Vec::new()));

        let state = TestServerState {
            create_response,
            derive_response,
            requests: Arc::clone(&requests),
        };

        let app = Router::new()
            .route("/auth/api-key", post(handle_create))
            .route("/auth/derive-api-key", get(handle_derive))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        (format!("http://{address}/"), requests, server)
    }

    async fn start_connection_drop_server() -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut create_stream, _) = listener.accept().await.unwrap();
            let create_request = read_request_line(&mut create_stream).await;
            server_requests.lock().await.push(create_request);
            drop(create_stream);

            let (mut derive_stream, _) = listener.accept().await.unwrap();
            let derive_request = read_request_line(&mut derive_stream).await;
            server_requests.lock().await.push(derive_request);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                API_CREDENTIALS_RESPONSE.len(),
                API_CREDENTIALS_RESPONSE,
            );
            derive_stream.write_all(response.as_bytes()).await.unwrap();
        });

        (format!("http://{address}/"), requests, server)
    }

    async fn read_request_line(stream: &mut TcpStream) -> String {
        let mut request = Vec::new();

        loop {
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&chunk[..count]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }

        String::from_utf8(request)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string()
    }

    async fn handle_create(
        State(state): State<TestServerState>,
        method: AxumMethod,
        uri: Uri,
        headers: HeaderMap,
    ) -> Response {
        let response = state.create_response;
        record_and_respond(state, method, uri, headers, response).await
    }

    async fn handle_derive(
        State(state): State<TestServerState>,
        method: AxumMethod,
        uri: Uri,
        headers: HeaderMap,
    ) -> Response {
        let response = state.derive_response;
        record_and_respond(state, method, uri, headers, response).await
    }

    async fn record_and_respond(
        state: TestServerState,
        method: AxumMethod,
        uri: Uri,
        headers: HeaderMap,
        response: TestResponse,
    ) -> Response {
        state.requests.lock().await.push(RecordedRequest {
            method,
            path: uri.path().to_string(),
            headers,
        });

        (
            response.status,
            [("content-type", "application/json")],
            response.body,
        )
            .into_response()
    }

    fn assert_credentials(credentials: &ApiCredentials) {
        assert_eq!(credentials.api_key.expose_secret(), "test-api-key");
        assert_eq!(credentials.secret.expose_secret(), "test-secret");
        assert_eq!(credentials.passphrase.expose_secret(), "test-passphrase");
    }

    fn assert_l1_headers(
        headers: &HeaderMap,
        private_key: &EvmPrivateKey,
        nonce: u64,
        timestamp_before: u64,
        timestamp_after: u64,
    ) {
        let address = headers.get("poly_address").unwrap().to_str().unwrap();
        let signature = headers.get("poly_signature").unwrap().to_str().unwrap();
        let timestamp = headers
            .get("poly_timestamp")
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let header_nonce = headers.get("poly_nonce").unwrap().to_str().unwrap();
        let (_, expected_signature) =
            sign_clob_auth(private_key, &timestamp.to_string(), nonce).unwrap();

        assert_eq!(address, TEST_ADDRESS);
        assert_eq!(signature, expected_signature);
        assert!(timestamp >= timestamp_before);
        assert!(timestamp <= timestamp_after);
        assert_eq!(header_nonce, nonce.to_string());
    }

    fn unix_seconds() -> u64 {
        get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000_000
    }
}

mod gamma {
    use nautilus_polymarket::http::{
        models::{FeeSchedule, GammaEvent, GammaMarket},
        query::GetGammaMarketsParamsBuilder,
    };
    use parking_lot::Mutex;
    use rust_decimal::Decimal;

    use super::*;

    // Exceeds the raw client's first backoff, including its maximum jitter
    const RETRY_AFTER_HINT: &str = "3";

    async fn retry_client(
        router: Router,
    ) -> (PolymarketGammaHttpClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let client = PolymarketGammaHttpClient::new(
            Some(format!("http://{address}")),
            1,
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 10,
                max_delay_ms: 10,
                jitter_ms: 0,
                operation_timeout_ms: Some(100),
                ..RetryConfig::default()
            },
        )
        .unwrap();

        (client, server)
    }

    fn load_fee_market(filename: &str) -> GammaMarket {
        serde_json::from_value(load_json(filename)).unwrap()
    }

    fn instrument_fee_schedule(instrument: &InstrumentAny) -> FeeSchedule {
        let InstrumentAny::BinaryOption(binary) = instrument else {
            panic!("expected a binary option instrument")
        };

        serde_json::from_value(
            binary
                .info
                .as_ref()
                .unwrap()
                .get("fee_schedule")
                .unwrap()
                .clone(),
        )
        .unwrap()
    }

    #[rstest]
    #[case::server_error(&[503, 200], "[]", None, 2)]
    #[case::rate_limit(&[429, 200], "[]", None, 2)]
    #[case::rate_limit_hint(&[429, 200], "[]", Some(RETRY_AFTER_HINT), 2)]
    #[case::server_error_hint(&[503, 200], "[]", Some(RETRY_AFTER_HINT), 2)]
    #[case::invalid_hint(&[503, 200], "[]", Some("invalid"), 2)]
    #[case::overflow_hint(&[503, 200], "[]", Some("18446744073709551615"), 2)]
    #[case::timeout(&[0, 200], "[]", None, 2)]
    #[case::exhausted(&[503], "[]", None, 4)]
    #[case::forbidden(&[403], "[]", None, 1)]
    #[case::decode(&[200], "invalid", None, 1)]
    #[tokio::test]
    async fn test_http_retries(
        #[case] statuses: &[u16],
        #[case] body: &'static str,
        #[case] retry_after: Option<&'static str>,
        #[case] expected_requests: usize,
    ) {
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let statuses = statuses.to_vec();
        let final_status = *statuses.last().unwrap();

        let router = Router::new().fallback(get(move || {
            let attempt = count.fetch_add(1, Ordering::Relaxed);
            let status = statuses[attempt.min(statuses.len() - 1)];
            async move {
                if status == 0 {
                    tokio::time::sleep(Duration::from_millis(1_400)).await;
                }

                let mut response =
                    (StatusCode::from_u16(status.max(200)).unwrap(), body).into_response();

                if let Some(value) = retry_after {
                    response
                        .headers_mut()
                        .insert("Retry-After", value.parse().unwrap());
                }

                response
            }
        }));

        let (client, server) = retry_client(router).await;
        let started = std::time::Instant::now();
        let result = client.inner().get_gamma_tags().await;

        assert_eq!(requests.load(Ordering::Relaxed), expected_requests);

        if final_status == 200 && body == "[]" {
            result.unwrap();
        } else if final_status == 200 {
            assert!(matches!(result, Err(Error::Serde(_))));
        } else {
            assert!(matches!(result, Err(Error::Http { status, .. }) if status == final_status));
        }

        if retry_after == Some(RETRY_AFTER_HINT) {
            let delay = Duration::from_secs(RETRY_AFTER_HINT.parse().unwrap());
            assert!(started.elapsed() >= delay);
        }

        server.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn test_http_retry_retains_completed_pages(#[values(false, true)] events: bool) {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&queries);
        let router = Router::new().fallback(get(move |uri: axum::http::Uri| {
            let mut queries = received.lock();
            queries.push(uri.query().unwrap_or_default().to_string());
            let response = if queries.len() == 2 {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            } else {
                let key = if events { "events" } else { "markets" };
                let row = if events {
                    serde_json::json!({"id": "event"})
                } else {
                    serde_json::to_value(load_fee_market("gamma_market.json")).unwrap()
                };

                axum::Json(serde_json::json!({
                    key: [row],
                    "next_cursor": if queries.len() == 1 { Some("next") } else { None },
                }))
                .into_response()
            };

            async { response }
        }));

        let (client, server) = retry_client(router).await;
        let count = if events {
            client
                .request_events_by_params(GetGammaEventsParams::default())
                .await
                .unwrap()
                .len()
        } else {
            client
                .request_markets_by_params(GetGammaMarketsParams::default())
                .await
                .unwrap()
                .len()
        };

        assert_eq!(count, 2);
        let queries = queries.lock();
        assert_eq!(queries.len(), 3);
        assert!(!queries[0].contains("after_cursor"));
        assert!(queries[1].contains("after_cursor=next"));
        assert_eq!(queries[1], queries[2]);
        server.abort();
    }

    #[rstest]
    #[case::indexing_lag(false, false)]
    #[case::http_recovers(true, false)]
    #[case::http_exhausted(true, true)]
    #[tokio::test]
    async fn test_slug_retries_have_one_http_retry_owner(
        #[case] http_error: bool,
        #[case] exhausted: bool,
    ) {
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let router = Router::new().fallback(get(move || {
            let attempt = count.fetch_add(1, Ordering::Relaxed);
            async move {
                if http_error && (attempt == 0 || exhausted) {
                    return (StatusCode::SERVICE_UNAVAILABLE, [("Retry-After", "1")])
                        .into_response();
                }

                axum::Json(if attempt == 0 {
                    serde_json::json!([])
                } else {
                    serde_json::json!([load_fee_market("gamma_market.json")])
                })
                .into_response()
            }
        }));

        let (client, server) = retry_client(router).await;
        let result = client
            .request_instruments_by_slugs_with_retry(vec!["slug".to_string()])
            .await;

        assert_eq!(
            requests.load(Ordering::Relaxed),
            if exhausted { 4 } else { 2 }
        );

        if exhausted {
            assert!(result.unwrap_err().to_string().contains("503"));
        } else {
            assert_eq!(result.unwrap().len(), 2);
        }

        server.abort();
    }

    #[rstest]
    #[case(GetGammaMarketsParamsBuilder::default().active(false).build().unwrap(), "active")]
    #[case(GetGammaMarketsParamsBuilder::default().closed(false).build().unwrap(), "closed")]
    #[case(GetGammaMarketsParamsBuilder::default().archived(false).build().unwrap(), "archived")]
    #[case(GetGammaMarketsParamsBuilder::default().id(vec![42]).build().unwrap(), "id")]
    #[case(GetGammaMarketsParamsBuilder::default().limit(1_u32).build().unwrap(), "limit")]
    #[case(GetGammaMarketsParamsBuilder::default().offset(0_u32).build().unwrap(), "offset")]
    #[case(GetGammaMarketsParamsBuilder::default().slug(vec!["other".into()]).build().unwrap(), "slug")]
    #[case(GetGammaMarketsParamsBuilder::default().clob_token_ids(vec![]).build().unwrap(), "clob_token_ids")]
    #[case(GetGammaMarketsParamsBuilder::default().condition_ids(vec!["condition".into()]).build().unwrap(), "condition_ids")]
    #[case(GetGammaMarketsParamsBuilder::default().question_ids(vec!["question".into()]).build().unwrap(), "question_ids")]
    #[case(GetGammaMarketsParamsBuilder::default().market_maker_address(vec!["maker".into()]).build().unwrap(), "market_maker_address")]
    #[case(GetGammaMarketsParamsBuilder::default().liquidity_num_min(dec!(1.25)).build().unwrap(), "liquidity_num_min")]
    #[case(GetGammaMarketsParamsBuilder::default().liquidity_num_max(dec!(8.75)).build().unwrap(), "liquidity_num_max")]
    #[case(GetGammaMarketsParamsBuilder::default().volume_num_min(dec!(2.5)).build().unwrap(), "volume_num_min")]
    #[case(GetGammaMarketsParamsBuilder::default().volume_num_max(dec!(9.5)).build().unwrap(), "volume_num_max")]
    #[case(GetGammaMarketsParamsBuilder::default().start_date_min("2026-01-01").build().unwrap(), "start_date_min")]
    #[case(GetGammaMarketsParamsBuilder::default().start_date_max("2026-12-31").build().unwrap(), "start_date_max")]
    #[case(GetGammaMarketsParamsBuilder::default().end_date_min("2027-01-01").build().unwrap(), "end_date_min")]
    #[case(GetGammaMarketsParamsBuilder::default().end_date_max("2027-12-31").build().unwrap(), "end_date_max")]
    #[case(GetGammaMarketsParamsBuilder::default().tag_id(vec![42]).build().unwrap(), "tag_id")]
    #[case(GetGammaMarketsParamsBuilder::default().related_tags(false).build().unwrap(), "related_tags")]
    #[case(GetGammaMarketsParamsBuilder::default().tag_match("any").build().unwrap(), "tag_match")]
    #[case(GetGammaMarketsParamsBuilder::default().decimalized(false).build().unwrap(), "decimalized")]
    #[case(GetGammaMarketsParamsBuilder::default().cyom(false).build().unwrap(), "cyom")]
    #[case(GetGammaMarketsParamsBuilder::default().rfq_enabled(false).build().unwrap(), "rfq_enabled")]
    #[case(GetGammaMarketsParamsBuilder::default().uma_resolution_status("resolved").build().unwrap(), "uma_resolution_status")]
    #[case(GetGammaMarketsParamsBuilder::default().game_id("game").build().unwrap(), "game_id")]
    #[case(GetGammaMarketsParamsBuilder::default().sports_market_types(vec!["moneyline".into()]).build().unwrap(), "sports_market_types")]
    #[case(GetGammaMarketsParamsBuilder::default().include_tag(false).build().unwrap(), "include_tag")]
    #[case(GetGammaMarketsParamsBuilder::default().locale("en").build().unwrap(), "locale")]
    #[tokio::test]
    async fn test_event_query_rejects_unsupported_params_before_http(
        #[case] params: GetGammaMarketsParams,
        #[case] field: &str,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let client = PolymarketGammaHttpClient::new(
            Some(format!("http://{address}")),
            1,
            RetryConfig::default(),
        )
        .unwrap();
        let error = client
            .request_instruments_by_event_query("unused", params)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Unsupported event query parameter '{field}'")
        );
        assert!(matches!(
            listener.accept(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[rstest]
    #[case("volumeNum")]
    #[case("liquidityNum")]
    #[case("unknown")]
    #[case("")]
    #[tokio::test]
    async fn test_event_query_rejects_unsupported_order_before_http(#[case] order: &str) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let client = PolymarketGammaHttpClient::new(
            Some(format!("http://{address}")),
            1,
            RetryConfig::default(),
        )
        .unwrap();
        let params = GetGammaMarketsParamsBuilder::default()
            .order(order)
            .max_markets(1_u32)
            .build()
            .unwrap();
        let error = client
            .request_instruments_by_event_query("unused", params)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Unsupported event query order field '{order}'")
        );
        assert!(matches!(
            listener.accept(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[rstest]
    #[case("liquidity")]
    #[case("volume")]
    #[case("volume24hr")]
    #[case("competitive")]
    #[case("spread")]
    #[case("best_bid")]
    #[case("one_day_price_change")]
    #[case("volume_1wk")]
    #[tokio::test]
    async fn test_event_sort_preserves_adjacent_decimal_values(
        #[case] field: &str,
        #[values(None, Some(true), Some(false))] ascending: Option<bool>,
    ) {
        let mut lower: GammaMarket =
            serde_json::from_str(include_str!("../../test_data/gamma_market.json")).unwrap();
        lower.clob_token_ids = serde_json::to_string(&["1", "2"]).unwrap();
        let mut higher = lower.clone();
        higher.clob_token_ids = serde_json::to_string(&["3", "4"]).unwrap();

        for (market, value) in [
            (&mut lower, dec!(0.1234567890123456789012345678)),
            (&mut higher, dec!(0.1234567890123456789012345679)),
        ] {
            match field {
                "liquidity" => market.liquidity_num = Some(value),
                "volume" => market.volume_num = Some(value),
                "volume24hr" => market.volume_24hr = Some(value),
                "competitive" => {}
                "spread" => market.spread = Some(value),
                "best_bid" => market.best_bid = Some(value),
                "one_day_price_change" => market.one_day_price_change = Some(value),
                "volume_1wk" => market.volume_1wk = Some(value),
                _ => unreachable!(),
            }
        }

        lower.competitive = Some(0.25);
        higher.competitive = Some(0.75);
        let mut event: GammaEvent =
            serde_json::from_str(include_str!("../../test_data/decimal_precision_event.json"))
                .unwrap();

        event.markets = if ascending == Some(true) {
            vec![higher, lower]
        } else {
            vec![lower, higher]
        };

        let response = serde_json::to_string(&vec![event]).unwrap();
        let router = axum::Router::new().route(
            "/events",
            axum::routing::get(move || {
                let response = response.clone();
                async move { response }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = PolymarketGammaHttpClient::new(
            Some(format!("http://{address}")),
            5,
            RetryConfig::default(),
        )
        .unwrap();

        let instruments = client
            .request_instruments_by_event_query(
                "precision",
                GetGammaMarketsParams {
                    order: Some(field.into()),
                    ascending,
                    max_markets: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        server.abort();
        assert_eq!(instruments.len(), 2);

        let expected = if ascending == Some(true) {
            ["1", "2"]
        } else {
            ["3", "4"]
        };

        assert_eq!(instruments[0].raw_symbol().as_str(), expected[0]);
        assert_eq!(instruments[1].raw_symbol().as_str(), expected[1]);
    }

    #[rstest]
    #[case("gamma_market_fee_crypto.json", false, dec!(0.07))]
    #[case("gamma_market_fee_sports.json", false, dec!(0.05))]
    #[case("gamma_market_fee_politics.json", false, dec!(0.01))]
    #[case("gamma_market_fee_zero_rate.json", false, Decimal::ZERO)]
    #[case("gamma_market_fee_crypto.json", true, Decimal::ZERO)]
    #[case("gamma_market_fee_zero_rate.json", true, Decimal::ZERO)]
    #[tokio::test]
    async fn test_request_instruments_by_slugs_resolves_fee_schedules(
        #[case] filename: &str,
        #[case] missing_schedule: bool,
        #[case] rate: Decimal,
    ) {
        let mut market = load_fee_market(filename);
        if missing_schedule {
            market.fee_schedule = None;
        } else if let Some(schedule) = market.fee_schedule.as_mut() {
            schedule.rate = rate;
            schedule.rebate_rate = dec!(0.25);
        }

        let response = serde_json::to_string(&vec![market]).unwrap();
        let fee_calls = Arc::new(AtomicUsize::new(0));
        let calls = fee_calls.clone();

        let router = axum::Router::new()
            .route(
                "/markets",
                axum::routing::get(move || {
                    let response = response.clone();
                    async move { response }
                }),
            )
            .route(
                "/fee-rate",
                get(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { include_str!("../../test_data/clob_fee_rate_response_nonzero.json") }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = PolymarketGammaHttpClient::new(
            Some(format!("http://{address}")),
            5,
            RetryConfig::default(),
        )
        .unwrap();
        let instruments = client
            .request_instruments_by_slugs(vec!["fee-market".to_string()])
            .await
            .unwrap();
        server.abort();

        assert_eq!(fee_calls.load(Ordering::SeqCst), 0);
        assert_eq!(instruments.len(), 2);

        for instrument in &instruments {
            let schedule = instrument_fee_schedule(instrument);
            assert_eq!(schedule.rate, rate);
            assert_eq!(schedule.rebate_rate, Decimal::ZERO);
            assert_eq!(schedule.exponent, Decimal::ONE);
            assert!(schedule.taker_only);
        }
    }
}

mod proxy {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use nautilus_network::websocket::proxy::ProxyUrl;

    use super::*;
    use crate::harness::proxy::spawn_rejecting_proxy;

    #[rstest]
    #[tokio::test]
    async fn authenticated_clob_http_client_uses_configured_proxy() {
        const USERNAME: &str = "proxytest";
        const SECRET: &str = "authenticated-clob-proxy-secret";
        let (proxy_addr, requests) = spawn_rejecting_proxy(1).await;
        let proxy_url =
            ProxyUrl::parse(format!("http://{USERNAME}:{SECRET}@{proxy_addr}")).unwrap();
        let credential = Credential::new(
            "fixture-key".into(),
            "Zml4dHVyZQ==".into(),
            "fixture-passphrase".into(),
        )
        .unwrap();
        let clob_auth = PolymarketClobHttpClient::new_with_proxy(
            credential,
            "0x0000000000000000000000000000000000000001".to_string(),
            Some("https://clob-auth.fixture".to_string()),
            2,
            Some(proxy_url),
        )
        .unwrap();

        let error = clob_auth
            .get_book("auth-token")
            .await
            .unwrap_err()
            .to_string();
        let requests = requests.lock().await;
        let request = requests.first().expect("captured CONNECT request");
        let request_line = request.lines().next().unwrap();
        let expected_auth = format!("Basic {}", BASE64.encode(format!("{USERNAME}:{SECRET}")));

        let auth = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("proxy-authorization")
                    .then_some(value.trim())
            })
            .expect("Proxy-Authorization header");

        assert_eq!(request_line, "CONNECT clob-auth.fixture:443 HTTP/1.1");
        assert_eq!(auth, expected_auth);
        assert!(!error.contains(SECRET));
        assert!(!error.contains(&BASE64.encode(SECRET)));
        assert!(!error.contains(&expected_auth));
    }
}
