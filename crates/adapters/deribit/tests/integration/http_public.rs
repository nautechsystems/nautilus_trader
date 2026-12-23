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

//! Integration tests for Deribit public HTTP API using a mock Axum server.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Json},
    routing::{get, post},
};
use dashmap::DashMap;
use nautilus_common::{cache::InstrumentLookupError, testing::wait_until_async};
use nautilus_deribit::{
    common::{consts::DERIBIT_VENUE, enums::DeribitEnvironment},
    http::{
        client::{DeribitHttpClient, DeribitRawHttpClient},
        error::DeribitHttpError,
        models::{DeribitCurrency, DeribitProductType},
        query::{
            DeribitExpirationKind, GetExpirationsParams, GetInstrumentParams, GetInstrumentsParams,
            GetLastTradesByInstrumentAndTimeParams, GetOrderBookParams,
            GetTradingViewChartDataParams,
        },
    },
};
use nautilus_model::{
    data::BarType,
    identifiers::{InstrumentId, Symbol},
    instruments::Instrument,
};
use nautilus_network::http::HttpClient;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug)]
enum RequiredInstrumentCachePath {
    Trades,
    Bars,
    BookSnapshot,
}

#[derive(Clone, Default)]
struct TestServerState {
    request_counts: Arc<DashMap<String, usize>>,
    last_request_params: Arc<DashMap<String, serde_json::Value>>,
    bulk_instrument_requests:
        Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>>,
}

fn load_test_data(filename: &str) -> serde_json::Value {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let path = format!("{manifest_dir}/test_data/{filename}");
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("Failed to load test data: {filename}"));
    serde_json::from_str(&content)
        .unwrap_or_else(|_| panic!("Failed to parse test data: {filename}"))
}

async fn start_test_server(state: TestServerState) -> SocketAddr {
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind test server");
    let addr = listener.local_addr().expect("Failed to get local addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("Test server failed");
    });

    addr
}

async fn wait_for_server(addr: SocketAddr) {
    let health_url = format!("http://{addr}/health");
    let http_client = HttpClient::builder().timeout_secs(1).build().unwrap();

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

async fn handle_jsonrpc_request(
    State(state): State<TestServerState>,
    Json(request): Json<serde_json::Value>,
) -> axum::response::Response {
    let method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = request.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
    let params = request.get("params").cloned();

    // Track request
    state
        .request_counts
        .entry(method.to_string())
        .and_modify(|count| *count += 1)
        .or_insert(1);

    if let Some(ref params) = params {
        state
            .last_request_params
            .insert(method.to_string(), params.clone());
    }

    // Route based on method field
    match method {
        "public/get_instrument" => handle_get_instrument(id, params).await,
        "public/get_instruments" => {
            if let Some(requests) = &state.bulk_instrument_requests {
                let (release, wait) = tokio::sync::oneshot::channel();
                requests.send(release).unwrap();
                wait.await.unwrap();
            }

            handle_get_instruments(id, params).await
        }
        "public/get_expirations" => handle_get_expirations(id, params).await,
        "public/get_last_trades_by_instrument_and_time" => handle_get_last_trades(id, params).await,
        "public/get_tradingview_chart_data" => handle_get_tradingview_chart_data(id, params).await,
        "public/get_order_book" => handle_get_order_book(id, params).await,
        _ => handle_method_not_found(id).await,
    }
}

async fn handle_get_instrument(id: u64, params: Option<Value>) -> axum::response::Response {
    let instrument_name = params
        .as_ref()
        .and_then(|p| p.get("instrument_name"))
        .and_then(|n| n.as_str())
        .map(|s| s.to_string());

    match instrument_name.as_deref() {
        Some("BTC-PERPETUAL") => {
            let mut data = load_test_data("http_get_instrument.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        Some("INVALID") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "Invalid params",
                "data": {
                    "param": "instrument_name",
                    "reason": "wrong format"
                }
            },
            "testnet": true
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": 13020,
                "message": "instrument_not_found"
            },
            "testnet": true
        }))
        .into_response(),
    }
}

async fn handle_get_instruments(id: u64, params: Option<Value>) -> axum::response::Response {
    let currency = params
        .as_ref()
        .and_then(|p| p.get("currency"))
        .and_then(|c| c.as_str())
        .map(|s| s.to_string());

    let kind = params
        .as_ref()
        .and_then(|p| p.get("kind"))
        .and_then(|k| k.as_str())
        .map(|s| s.to_string());

    match currency.as_deref() {
        Some("BTC") => {
            let mut data = load_test_data("http_get_instruments.json");
            data["id"] = json!(id);

            // If kind is specified, filter the results
            if let Some(kind_str) = kind
                && let Some(result) = data.get_mut("result")
                && let Some(instruments) = result.as_array_mut()
            {
                instruments.retain(|inst| {
                    inst.get("kind")
                        .and_then(|k| k.as_str())
                        .is_some_and(|k| k == kind_str)
                });
            }

            Json(data).into_response()
        }
        Some("INVALID") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "Invalid params",
                "data": {
                    "param": "currency",
                    "reason": "invalid currency"
                }
            },
            "testnet": true
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": [],
            "testnet": true
        }))
        .into_response(),
    }
}

async fn handle_get_expirations(id: u64, params: Option<Value>) -> axum::response::Response {
    let currency = params
        .as_ref()
        .and_then(|p| p.get("currency"))
        .and_then(|c| c.as_str())
        .map(|s| s.to_string());

    let kind = params
        .as_ref()
        .and_then(|p| p.get("kind"))
        .and_then(|k| k.as_str())
        .map(|s| s.to_string());

    match (currency.as_deref(), kind.as_deref()) {
        (Some("BTC"), Some("option")) => {
            let mut data = load_test_data("http_get_expirations_btc_option.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        (Some("any"), Some("any")) => {
            let mut data = load_test_data("http_get_expirations_any.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "Invalid params",
                "data": {
                    "param": "currency",
                    "reason": "unsupported test parameters"
                }
            },
            "testnet": false
        }))
        .into_response(),
    }
}

async fn handle_get_last_trades(id: u64, params: Option<Value>) -> axum::response::Response {
    let instrument_name = params
        .as_ref()
        .and_then(|p| p.get("instrument_name"))
        .and_then(|n| n.as_str())
        .map(|s| s.to_string());

    match instrument_name.as_deref() {
        Some("ETH-PERPETUAL") => {
            let mut data = load_test_data("http_get_last_trades.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        Some("INVALID") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "Invalid params",
                "data": {
                    "param": "instrument_name",
                    "reason": "wrong format"
                }
            },
            "testnet": false
        }))
        .into_response(),
        Some("NONEXISTENT") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": 13020,
                "message": "instrument_not_found"
            },
            "testnet": false
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "has_more": false,
                "trades": []
            },
            "testnet": false
        }))
        .into_response(),
    }
}

async fn handle_get_tradingview_chart_data(
    id: u64,
    params: Option<Value>,
) -> axum::response::Response {
    let instrument_name = params
        .as_ref()
        .and_then(|p| p.get("instrument_name"))
        .and_then(|n| n.as_str())
        .map(|s| s.to_string());

    match instrument_name.as_deref() {
        Some("BTC-PERPETUAL") => {
            let mut data = load_test_data("http_get_tradingview_chart_data.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        Some("INVALID") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "Invalid params",
                "data": {
                    "param": "instrument_name",
                    "reason": "wrong format"
                }
            },
            "testnet": false
        }))
        .into_response(),
        Some("NONEXISTENT") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": 13020,
                "message": "instrument_not_found"
            },
            "testnet": false
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "status": "no_data",
                "ticks": [],
                "open": [],
                "high": [],
                "low": [],
                "close": [],
                "volume": [],
                "cost": []
            },
            "testnet": false
        }))
        .into_response(),
    }
}

async fn handle_get_order_book(id: u64, params: Option<Value>) -> axum::response::Response {
    let instrument_name = params
        .as_ref()
        .and_then(|p| p.get("instrument_name"))
        .and_then(|n| n.as_str())
        .map(|s| s.to_string());

    match instrument_name.as_deref() {
        Some("BTC-PERPETUAL") => {
            let mut data = load_test_data("http_get_order_book.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        Some("INVALID") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "Invalid params",
                "data": {
                    "param": "instrument_name",
                    "reason": "wrong format"
                }
            },
            "testnet": false
        }))
        .into_response(),
        Some("NONEXISTENT") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": 13020,
                "message": "instrument_not_found"
            },
            "testnet": false
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "asks": [],
                "bids": [],
                "best_ask_price": null,
                "best_bid_price": null,
                "best_ask_amount": null,
                "best_bid_amount": null,
                "instrument_name": "",
                "state": "open",
                "timestamp": 0
            },
            "testnet": false
        }))
        .into_response(),
    }
}

async fn handle_method_not_found(id: u64) -> axum::response::Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32601,
            "message": "Method not found"
        },
        "testnet": true
    }))
    .into_response()
}

fn create_router(state: TestServerState) -> Router {
    Router::new()
        .route("/api/v2", post(handle_jsonrpc_request))
        .route("/health", get(|| async { "OK" }))
        .with_state(state)
}

async fn start_raw_response_server(status: StatusCode, body: impl Into<String>) -> SocketAddr {
    let body = body.into();
    let app = Router::new()
        .route(
            "/api/v2",
            post(move || {
                let body = body.clone();
                async move { (status, body) }
            }),
        )
        .route("/health", get(|| async { "OK" }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind test server");
    let addr = listener.local_addr().expect("Failed to get local addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("Test server failed");
    });

    addr
}

async fn client_with_instrument_response(response: Value) -> DeribitHttpClient {
    let addr = start_raw_response_server(StatusCode::OK, response.to_string()).await;
    wait_for_server(addr).await;
    DeribitHttpClient::new(
        Some(format!("http://{addr}/api/v2")),
        DeribitEnvironment::Testnet,
        5,
        0,
        1000,
        10_000,
        None,
    )
    .unwrap()
}

async fn get_instrument_from_raw_response(
    status: StatusCode,
    body: &'static str,
) -> DeribitHttpError {
    let addr = start_raw_response_server(status, body).await;
    wait_for_server(addr).await;

    let client = DeribitRawHttpClient::new(
        Some(format!("http://{addr}/api/v2")),
        DeribitEnvironment::Mainnet,
        5,
        0,
        1000,
        10_000,
        None,
    )
    .unwrap();

    let params = GetInstrumentParams {
        instrument_name: "BTC-PERPETUAL".to_string(),
    };

    client.get_instrument(params).await.unwrap_err()
}

#[rstest]
#[tokio::test]
async fn test_non_json_response_returns_unexpected_status() {
    let error =
        get_instrument_from_raw_response(StatusCode::BAD_REQUEST, "<html>Bad Request</html>").await;

    match error {
        DeribitHttpError::UnexpectedStatus { status, body, .. } => {
            assert_eq!(status, 400);
            assert_eq!(body, "<html>Bad Request</html>");
        }
        other => panic!("Expected UnexpectedStatus, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_json_response_with_invalid_result_returns_json_error() {
    let error = get_instrument_from_raw_response(
        StatusCode::OK,
        r#"{"jsonrpc":"2.0","id":1,"result":{"unexpected":true}}"#,
    )
    .await;

    match error {
        DeribitHttpError::JsonError(message) => {
            assert!(message.contains("missing field"), "{message}");
        }
        other => panic!("Expected JsonError, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_deribit_instrument_timestamp_precedes_later_request() {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_test_server(TestServerState {
        bulk_instrument_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    wait_for_server(addr).await;

    let client = DeribitHttpClient::new(
        Some(format!("http://{addr}/api/v2")),
        DeribitEnvironment::Mainnet,
        5,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::new(Symbol::from("BTC-PERPETUAL"), *DERIBIT_VENUE);
    let earlier =
        client.request_instruments(DeribitCurrency::BTC, Some(DeribitProductType::Future));

    let later = async {
        let release = tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let instrument = client.request_instrument(instrument_id).await.unwrap();
        release.send(()).unwrap();
        instrument
    };

    let (earlier, later) = tokio::join!(earlier, later);
    let earlier = earlier
        .unwrap()
        .into_iter()
        .find(|instrument| instrument.id() == instrument_id)
        .unwrap();
    assert_eq!(later.id(), instrument_id);
    assert!(earlier.ts_init() < later.ts_init());
}

#[rstest]
#[case::trades(RequiredInstrumentCachePath::Trades)]
#[case::bars(RequiredInstrumentCachePath::Bars)]
#[case::book_snapshot(RequiredInstrumentCachePath::BookSnapshot)]
#[tokio::test]
async fn test_public_market_data_request_missing_cached_instrument_returns_lookup_error(
    #[case] path: RequiredInstrumentCachePath,
) {
    let client = DeribitHttpClient::new(
        Some("http://127.0.0.1:9/api/v2".to_string()),
        DeribitEnvironment::Mainnet,
        1,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::new(Symbol::from("BTC-PERPETUAL"), *DERIBIT_VENUE);

    let result = match path {
        RequiredInstrumentCachePath::Trades => client
            .request_trades(instrument_id, None, None, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::Bars => {
            let bar_type = BarType::from("BTC-PERPETUAL.DERIBIT-1-MINUTE-LAST-EXTERNAL");
            client
                .request_bars(bar_type, None, None, None)
                .await
                .map(|_| ())
        }
        RequiredInstrumentCachePath::BookSnapshot => client
            .request_book_snapshot(instrument_id, None)
            .await
            .map(|_| ()),
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        InstrumentLookupError::not_found(instrument_id).to_string()
    );
}

#[tokio::test]
async fn test_get_instrument_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet,
        5,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();

    let params = GetInstrumentParams {
        instrument_name: "BTC-PERPETUAL".to_string(),
    };

    let result = client.get_instrument(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let instrument = response.result.expect("Response should have result");

    assert_eq!(instrument.instrument_name, "BTC-PERPETUAL");
    assert_eq!(instrument.instrument_id, 124_972);
    assert_eq!(instrument.base_currency, "BTC");
    assert_eq!(instrument.quote_currency, "USD");
    assert_eq!(instrument.contract_size, dec!(10.0));
    assert_eq!(instrument.tick_size, dec!(0.5));
    assert_eq!(instrument.min_trade_amount, dec!(10.0));
    assert!(instrument.is_active);
    assert_eq!(instrument.kind, DeribitProductType::Future);

    assert_eq!(
        *state
            .request_counts
            .get("public/get_instrument")
            .expect("Request count should be tracked"),
        1
    );
}

#[tokio::test]
async fn test_request_instrument_rejects_unknown_instrument_type() {
    let mut response = load_test_data("http_get_instrument.json");
    response["result"]["instrument_type"] = json!("quanto");
    let client = client_with_instrument_response(response).await;

    let error = client
        .request_instrument(InstrumentId::from("BTC-PERPETUAL.DERIBIT"))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Unsupported Deribit instrument_type \"quanto\""
    );
}

#[tokio::test]
async fn test_get_instrument_invalid_params() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetInstrumentParams {
        instrument_name: "INVALID".to_string(),
    };

    let result = client.get_instrument(params).await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    match err {
        DeribitHttpError::ValidationError(msg) => {
            assert!(msg.contains("Invalid params"));
            assert!(msg.contains("instrument_name"));
        }
        other => panic!("Expected ValidationError, was: {other:?}"),
    }
}

#[tokio::test]
async fn test_get_instrument_not_found() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetInstrumentParams {
        instrument_name: "NONEXISTENT-INSTRUMENT".to_string(),
    };

    let result = client.get_instrument(params).await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    match err {
        DeribitHttpError::DeribitError {
            error_code,
            message,
            ..
        } => {
            assert_eq!(error_code, 13020);
            assert!(message.contains("instrument_not_found"));
        }
        other => panic!("Expected DeribitError with code 13020, was: {other:?}"),
    }
}

#[tokio::test]
async fn test_get_instruments_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetInstrumentsParams::new(DeribitCurrency::BTC);
    let result = client.get_instruments(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let instruments = response.result.expect("Response should have result");

    assert_eq!(instruments.len(), 4, "Should return 4 instruments");

    let perpetual = &instruments[0];
    assert_eq!(perpetual.instrument_name, "BTC-PERPETUAL");
    assert_eq!(perpetual.kind, DeribitProductType::Future);
    assert_eq!(perpetual.base_currency, "BTC");
    assert!(perpetual.is_active);

    let future = &instruments[1];
    assert_eq!(future.instrument_name, "BTC-27DEC24");
    assert_eq!(future.kind, DeribitProductType::Future);
    assert_eq!(future.expiration_timestamp, Some(1_735_300_800_000));

    let option = &instruments[2];
    assert_eq!(option.instrument_name, "BTC-27DEC24-100000-C");
    assert_eq!(option.kind, DeribitProductType::Option);
    assert_eq!(option.strike, Some(dec!(100000.0)));

    let combo = &instruments[3];
    assert_eq!(combo.instrument_name, "BTC-COMBO-1");
    assert_eq!(combo.kind, DeribitProductType::FutureCombo);

    assert_eq!(
        *state
            .request_counts
            .get("public/get_instruments")
            .expect("Request count should be tracked"),
        1
    );
}

#[tokio::test]
async fn test_request_instruments_skips_unknown_instrument_type() {
    let mut response = load_test_data("http_get_instruments.json");
    let rows = response["result"].as_array_mut().unwrap();
    rows.truncate(2);
    rows[0]["instrument_type"] = json!("quanto");
    let client = client_with_instrument_response(response).await;

    let instruments = client
        .request_instruments(DeribitCurrency::BTC, Some(DeribitProductType::Future))
        .await
        .unwrap();
    let mapped: Vec<_> = instruments
        .iter()
        .map(|instrument| (instrument.id(), instrument.is_inverse()))
        .collect();

    assert_eq!(
        mapped,
        vec![(InstrumentId::from("BTC-27DEC24.DERIBIT"), true)]
    );
}

#[tokio::test]
async fn test_get_instruments_with_kind_filter() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetInstrumentsParams::with_kind(DeribitCurrency::BTC, DeribitProductType::Option);
    let result = client.get_instruments(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let instruments = response.result.expect("Response should have result");

    assert_eq!(instruments.len(), 1);

    let option = &instruments[0];
    assert_eq!(option.instrument_name, "BTC-27DEC24-100000-C");
    assert_eq!(option.kind, DeribitProductType::Option);
}

#[tokio::test]
async fn test_get_instruments_empty_result() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetInstrumentsParams::new(DeribitCurrency::ETH);
    let result = client.get_instruments(params).await;

    assert!(result.is_ok());
    let response = result.unwrap();
    let instruments = response.result.expect("Response should have result");
    assert_eq!(instruments.len(), 0);
}

#[tokio::test]
async fn test_get_expirations_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetExpirationsParams::new("BTC", DeribitExpirationKind::Option);
    let result = client.get_expirations(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let expirations_response = response.result.expect("Response should have result");
    let expirations = expirations_response
        .expirations_for_currency("BTC")
        .expect("BTC expirations should exist");

    assert_eq!(expirations.option.len(), 11);
    assert_eq!(expirations.option[0], "20MAY26");
    assert_eq!(expirations.option[10], "26MAR27");
    assert!(expirations.future.is_empty());

    assert_eq!(
        *state
            .request_counts
            .get("public/get_expirations")
            .expect("Request count should be tracked"),
        1
    );

    let captured_params = state
        .last_request_params
        .get("public/get_expirations")
        .expect("Params should be captured");
    assert_eq!(
        captured_params.get("currency").unwrap().as_str(),
        Some("BTC")
    );
    assert_eq!(
        captured_params.get("kind").unwrap().as_str(),
        Some("option")
    );
}

#[tokio::test]
async fn test_get_expirations_any_currency_direct_shape() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetExpirationsParams::new("any", DeribitExpirationKind::Any);
    let result = client.get_expirations(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let expirations_response = response.result.expect("Response should have result");
    let expirations = expirations_response
        .expirations_for_currency("any")
        .expect("Direct expirations should exist");

    assert_eq!(expirations.option.len(), 11);
    assert_eq!(expirations.future.len(), 13);
    assert_eq!(expirations.future[12], "PERPETUAL");
}

#[tokio::test]
async fn test_request_option_expirations_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet,
        5,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();

    let expirations = client
        .request_option_expirations(DeribitCurrency::BTC)
        .await
        .expect("Request should succeed");

    assert_eq!(expirations.len(), 11);
    assert_eq!(expirations[0], "20MAY26");
    assert_eq!(expirations[10], "26MAR27");

    let captured_params = state
        .last_request_params
        .get("public/get_expirations")
        .expect("Params should be captured");
    assert_eq!(
        captured_params.get("currency").unwrap().as_str(),
        Some("BTC")
    );
    assert_eq!(
        captured_params.get("kind").unwrap().as_str(),
        Some("option")
    );
}

#[tokio::test]
async fn test_get_last_trades_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetLastTradesByInstrumentAndTimeParams::new(
        "ETH-PERPETUAL",
        1_766_332_000_000, // start_timestamp
        1_766_332_100_000, // end_timestamp
        Some(10),          // count
        Some("asc".to_string()),
    );

    let result = client.get_last_trades_by_instrument_and_time(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let trades_response = response.result.expect("Response should have result");

    assert!(trades_response.has_more, "has_more should be true");
    assert_eq!(trades_response.trades.len(), 10, "Should return 10 trades");

    // Verify first trade
    let first_trade = &trades_response.trades[0];
    assert_eq!(first_trade.instrument_name, "ETH-PERPETUAL");
    assert_eq!(first_trade.direction, "sell");
    assert_eq!(first_trade.price, dec!(2968.3));
    assert_eq!(first_trade.amount, dec!(1.0));
    assert_eq!(first_trade.trade_id, "ETH-284830839");
    assert_eq!(first_trade.trade_seq, 203_024_587);
    assert_eq!(first_trade.tick_direction, 0);
    assert_eq!(first_trade.index_price, Some(dec!(2967.73)));
    assert_eq!(first_trade.mark_price, Some(dec!(2968.01)));

    // Verify last trade (buy order with larger size)
    let last_trade = &trades_response.trades[9];
    assert_eq!(last_trade.direction, "buy");
    assert_eq!(last_trade.amount, dec!(106.0));
    assert_eq!(last_trade.trade_id, "ETH-284830854");

    // Verify request was tracked
    assert_eq!(
        *state
            .request_counts
            .get("public/get_last_trades_by_instrument_and_time")
            .expect("Request count should be tracked"),
        1
    );

    // Verify params were captured correctly
    let captured_params = state
        .last_request_params
        .get("public/get_last_trades_by_instrument_and_time")
        .expect("Params should be captured");
    assert_eq!(
        captured_params.get("instrument_name").unwrap().as_str(),
        Some("ETH-PERPETUAL")
    );
    assert_eq!(
        captured_params.get("start_timestamp").unwrap().as_i64(),
        Some(1_766_332_000_000)
    );
    assert_eq!(
        captured_params.get("end_timestamp").unwrap().as_i64(),
        Some(1_766_332_100_000)
    );
}

#[tokio::test]
async fn test_get_last_trades_invalid_params() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetLastTradesByInstrumentAndTimeParams::new(
        "INVALID",
        1_766_332_000_000,
        1_766_332_100_000,
        None,
        None,
    );

    let result = client.get_last_trades_by_instrument_and_time(params).await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    match err {
        DeribitHttpError::ValidationError(msg) => {
            assert!(msg.contains("Invalid params"));
            assert!(msg.contains("instrument_name"));
        }
        other => panic!("Expected ValidationError, was: {other:?}"),
    }
}

#[tokio::test]
async fn test_get_last_trades_instrument_not_found() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetLastTradesByInstrumentAndTimeParams::new(
        "NONEXISTENT",
        1_766_332_000_000,
        1_766_332_100_000,
        None,
        None,
    );

    let result = client.get_last_trades_by_instrument_and_time(params).await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    match err {
        DeribitHttpError::DeribitError {
            error_code,
            message,
            ..
        } => {
            assert_eq!(error_code, 13020);
            assert!(message.contains("instrument_not_found"));
        }
        other => panic!("Expected DeribitError with code 13020, was: {other:?}"),
    }
}

#[tokio::test]
async fn test_get_tradingview_chart_data_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetTradingViewChartDataParams::new(
        "BTC-PERPETUAL".to_string(),
        1_766_483_460_000, // start_timestamp
        1_766_483_700_000, // end_timestamp
        "1".to_string(),   // resolution (1 minute)
    );

    let result = client.get_tradingview_chart_data(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let chart_data = response.result.expect("Response should have result");

    assert_eq!(chart_data.status, "ok");
    assert_eq!(chart_data.ticks.len(), 5, "Should return 5 data points");
    assert_eq!(chart_data.open.len(), 5);
    assert_eq!(chart_data.high.len(), 5);
    assert_eq!(chart_data.low.len(), 5);
    assert_eq!(chart_data.close.len(), 5);
    assert_eq!(chart_data.volume.len(), 5);

    // Verify first bar data
    assert_eq!(chart_data.ticks[0], 1_766_483_460_000);
    assert_eq!(chart_data.open[0], dec!(87451.0));
    assert_eq!(chart_data.high[0], dec!(87456.5));
    assert_eq!(chart_data.low[0], dec!(87451.0));
    assert_eq!(chart_data.close[0], dec!(87456.5));
    assert_eq!(chart_data.volume[0], dec!(2.94375216));

    // Verify last bar data
    assert_eq!(chart_data.ticks[4], 1_766_483_700_000);
    assert_eq!(chart_data.open[4], dec!(87456.0));
    assert_eq!(chart_data.high[4], dec!(87456.5));
    assert_eq!(chart_data.low[4], dec!(87456.0));
    assert_eq!(chart_data.close[4], dec!(87456.0));
    assert_eq!(chart_data.volume[4], dec!(0.1018798));

    // Verify request was tracked
    assert_eq!(
        *state
            .request_counts
            .get("public/get_tradingview_chart_data")
            .expect("Request count should be tracked"),
        1
    );

    // Verify params were captured correctly
    let captured_params = state
        .last_request_params
        .get("public/get_tradingview_chart_data")
        .expect("Params should be captured");
    assert_eq!(
        captured_params.get("instrument_name").unwrap().as_str(),
        Some("BTC-PERPETUAL")
    );
    assert_eq!(
        captured_params.get("start_timestamp").unwrap().as_i64(),
        Some(1_766_483_460_000)
    );
    assert_eq!(
        captured_params.get("end_timestamp").unwrap().as_i64(),
        Some(1_766_483_700_000)
    );
    assert_eq!(
        captured_params.get("resolution").unwrap().as_str(),
        Some("1")
    );
}

#[tokio::test]
async fn test_get_tradingview_chart_data_instrument_not_found() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetTradingViewChartDataParams::new(
        "NONEXISTENT".to_string(),
        1_766_483_460_000,
        1_766_483_700_000,
        "1".to_string(),
    );

    let result = client.get_tradingview_chart_data(params).await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    match err {
        DeribitHttpError::DeribitError {
            error_code,
            message,
            ..
        } => {
            assert_eq!(error_code, 13020);
            assert!(message.contains("instrument_not_found"));
        }
        other => panic!("Expected DeribitError with code 13020, was: {other:?}"),
    }
}

#[tokio::test]
async fn test_get_order_book_success() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetOrderBookParams::new("BTC-PERPETUAL".to_string(), Some(20));
    let result = client.get_order_book(params).await;

    assert!(result.is_ok(), "Request should succeed");
    let response = result.unwrap();
    let order_book = response.result.expect("Response should have result");

    assert_eq!(order_book.instrument_name, "BTC-PERPETUAL");
    assert_eq!(order_book.state, "open");
    assert_eq!(order_book.bids.len(), 20, "Should return 20 bid levels");
    assert_eq!(order_book.asks.len(), 20, "Should return 20 ask levels");

    // Verify best bid
    assert_eq!(order_book.best_bid_price, Some(dec!(87002.5)));
    assert_eq!(order_book.best_bid_amount, Some(dec!(199190.0)));

    // Verify best ask
    assert_eq!(order_book.best_ask_price, Some(dec!(87003.0)));
    assert_eq!(order_book.best_ask_amount, Some(dec!(125090.0)));

    // Verify first bid level
    assert_eq!(order_book.bids[0][0], dec!(87002.5)); // price
    assert_eq!(order_book.bids[0][1], dec!(199190.0)); // amount

    // Verify first ask level
    assert_eq!(order_book.asks[0][0], dec!(87003.0)); // price
    assert_eq!(order_book.asks[0][1], dec!(125090.0)); // amount

    // Verify timestamp
    assert_eq!(order_book.timestamp, 1_766_554_855_140);

    // Verify request was tracked
    assert_eq!(
        *state
            .request_counts
            .get("public/get_order_book")
            .expect("Request count should be tracked"),
        1
    );

    // Verify params were captured correctly
    let captured_params = state
        .last_request_params
        .get("public/get_order_book")
        .expect("Params should be captured");
    assert_eq!(
        captured_params.get("instrument_name").unwrap().as_str(),
        Some("BTC-PERPETUAL")
    );
    assert_eq!(captured_params.get("depth").unwrap().as_i64(), Some(20));
}

#[tokio::test]
async fn test_get_order_book_instrument_not_found() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    wait_for_server(addr).await;

    let base_url = format!("http://{addr}/api/v2");
    let client = DeribitRawHttpClient::new(
        Some(base_url),
        DeribitEnvironment::Mainnet, // environment
        5,                           // timeout_secs
        3,                           // max_retries
        1000,                        // retry_delay_ms
        10_000,                      // retry_delay_max_ms
        None,                        // proxy_url
    )
    .unwrap();

    let params = GetOrderBookParams::new("NONEXISTENT".to_string(), None);
    let result = client.get_order_book(params).await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    match err {
        DeribitHttpError::DeribitError {
            error_code,
            message,
            ..
        } => {
            assert_eq!(error_code, 13020);
            assert!(message.contains("instrument_not_found"));
        }
        other => panic!("Expected DeribitError with code 13020, was: {other:?}"),
    }
}
