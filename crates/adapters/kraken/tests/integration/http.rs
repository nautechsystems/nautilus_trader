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

//! Integration tests for the Kraken HTTP client using a mock Axum server.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{Query, Request},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use jiff::Timestamp;
use nautilus_common::{
    cache::INSTRUMENT_NOT_FOUND,
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent, DataResponse,
        data::{
            BarsResponse, InstrumentResponse, RequestInstrument, RequestTrades, TradesResponse,
        },
    },
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_kraken::{
    common::{
        consts::KRAKEN_CLIENT_ID,
        enums::{
            KrakenApiResult, KrakenEnvironment, KrakenOrderSide, KrakenOrderStatus,
            KrakenOrderType, KrakenProductType, KrakenSendStatus,
        },
    },
    config::KrakenDataClientConfig,
    data::{KrakenFuturesDataClient, KrakenSpotDataClient},
    http::{
        KrakenFuturesHttpClient, KrakenFuturesRawHttpClient, KrakenHttpError,
        KrakenSpotAddOrderParamsBuilder, KrakenSpotCancelOrderParamsBuilder, KrakenSpotHttpClient,
        KrakenSpotRawHttpClient,
    },
};
use nautilus_model::{
    data::{Bar, BarType, TradeTick},
    enums::{
        AccountType, MarketStatusAction, OrderSide as ModelOrderSide, OrderStatus,
        OrderType as ModelOrderType, TimeInForce, TriggerType,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, VenueOrderId},
    instruments::{CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny},
    types::{Currency, Price, Quantity, fixed::FIXED_PRECISION},
};
use nautilus_network::http::HttpClient;
use nautilus_testkit::events::{collect_data_events_until_response, drain_data_events};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;

#[derive(Clone)]
struct TestServerState {
    open_orders_count: Arc<AtomicUsize>,
    rate_limit_after: Arc<AtomicUsize>,
    last_trades_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    last_ohlc_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    last_executions_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    add_order_calls: Arc<AtomicUsize>,
    add_order_batch_calls: Arc<AtomicUsize>,
    /// When true, `/0/private/TradeBalance` returns an API error instead of the normal fixture.
    trade_balance_error: Arc<AtomicBool>,
    /// When set, `/0/private/TradeBalance` returns this JSON string instead of the fixture file.
    trade_balance_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Captures the last raw body posted to `/0/private/TradeBalance` for assertion.
    last_trade_balance_body: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/0/private/BalanceEx` returns this JSON string instead of the fixture file.
    balance_ex_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When true, `/0/private/OpenPositions` returns an empty positions map.
    open_positions_empty: Arc<AtomicBool>,
    /// When set, `/0/private/OpenPositions` returns this JSON string instead of the fixture file.
    open_positions_json: Arc<tokio::sync::Mutex<Option<String>>>,
    trade_volume_request_count: Arc<AtomicUsize>,
    trade_volume_failures_remaining: Arc<AtomicUsize>,
    /// When true, `/0/private/TradeVolume` returns a Kraken API permission error.
    trade_volume_api_error: Arc<AtomicBool>,
    trade_volume_bodies: Arc<tokio::sync::Mutex<Vec<Value>>>,
    trade_volume_omitted_fee: Arc<tokio::sync::Mutex<Option<String>>>,
    trade_volume_omitted_maker_fee: Arc<tokio::sync::Mutex<Option<String>>>,
    spot_asset_pairs_empty: Arc<AtomicBool>,
    /// When true, `/0/public/AssetPairs` also returns a legacy-named pair whose key differs
    /// from its altname (`XXBTZEUR` / `XBTEUR`).
    spot_asset_pairs_legacy: Arc<AtomicBool>,
    /// When set, `/0/private/OpenOrders` returns this JSON string instead of the fixture file.
    open_orders_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/0/private/ClosedOrders` returns this JSON string instead of the fixture file.
    closed_orders_json: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `/0/private/TradesHistory` returns this JSON string instead of the fixture file.
    trades_history_json: Arc<tokio::sync::Mutex<Option<String>>>,
    spot_asset_pairs_tokenized_duplicate: Arc<AtomicBool>,
    spot_asset_pairs_request_count: Arc<AtomicUsize>,
    futures_instruments_empty: Arc<AtomicBool>,
    futures_instruments_over_precision: Arc<AtomicBool>,
    futures_instruments_request_count: Arc<AtomicUsize>,
    /// When set, the futures candles endpoint returns this JSON string instead of the fixture file.
    futures_candles_json: Arc<tokio::sync::Mutex<Option<String>>>,
    last_candles_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    /// When set, the futures executions endpoint returns this many rows per page.
    futures_executions_page: Arc<tokio::sync::Mutex<Option<usize>>>,
    futures_executions_requests: Arc<AtomicUsize>,
    /// Spot trades responses by their `since`, returned instead of the fixture file.
    spot_trades_pages: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
    trades_requests: Arc<AtomicUsize>,
    trade_refill_failure: Arc<OnceLock<TradeRefillFailure>>,
    invalid_funding_time: Arc<AtomicBool>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            open_orders_count: Arc::new(AtomicUsize::new(0)),
            rate_limit_after: Arc::new(AtomicUsize::new(usize::MAX)), // No rate limit
            last_trades_query: Arc::new(tokio::sync::Mutex::new(None)),
            last_ohlc_query: Arc::new(tokio::sync::Mutex::new(None)),
            last_executions_query: Arc::new(tokio::sync::Mutex::new(None)),
            add_order_calls: Arc::new(AtomicUsize::new(0)),
            add_order_batch_calls: Arc::new(AtomicUsize::new(0)),
            trade_balance_error: Arc::new(AtomicBool::new(false)),
            trade_balance_json: Arc::new(tokio::sync::Mutex::new(None)),
            last_trade_balance_body: Arc::new(tokio::sync::Mutex::new(None)),
            balance_ex_json: Arc::new(tokio::sync::Mutex::new(None)),
            open_positions_empty: Arc::new(AtomicBool::new(false)),
            open_positions_json: Arc::new(tokio::sync::Mutex::new(None)),
            trade_volume_request_count: Arc::new(AtomicUsize::new(0)),
            trade_volume_failures_remaining: Arc::new(AtomicUsize::new(0)),
            trade_volume_api_error: Arc::new(AtomicBool::new(false)),
            trade_volume_bodies: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            trade_volume_omitted_fee: Arc::new(tokio::sync::Mutex::new(None)),
            trade_volume_omitted_maker_fee: Arc::new(tokio::sync::Mutex::new(None)),
            spot_asset_pairs_empty: Arc::new(AtomicBool::new(false)),
            spot_asset_pairs_legacy: Arc::new(AtomicBool::new(false)),
            open_orders_json: Arc::new(tokio::sync::Mutex::new(None)),
            closed_orders_json: Arc::new(tokio::sync::Mutex::new(None)),
            trades_history_json: Arc::new(tokio::sync::Mutex::new(None)),
            spot_asset_pairs_tokenized_duplicate: Arc::new(AtomicBool::new(false)),
            spot_asset_pairs_request_count: Arc::new(AtomicUsize::new(0)),
            futures_instruments_empty: Arc::new(AtomicBool::new(false)),
            futures_instruments_over_precision: Arc::new(AtomicBool::new(false)),
            futures_instruments_request_count: Arc::new(AtomicUsize::new(0)),
            futures_candles_json: Arc::new(tokio::sync::Mutex::new(None)),
            last_candles_query: Arc::new(tokio::sync::Mutex::new(None)),
            futures_executions_page: Arc::new(tokio::sync::Mutex::new(None)),
            futures_executions_requests: Arc::new(AtomicUsize::new(0)),
            spot_trades_pages: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            trades_requests: Arc::new(AtomicUsize::new(0)),
            trade_refill_failure: Arc::default(),
            invalid_funding_time: Arc::new(AtomicBool::new(false)),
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

/// An inverse contract for the `PI_ETHUSD` rows the futures fixtures carry, which the
/// instruments fixture does not list.
fn create_test_inverse_futures_instrument() -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(InstrumentId::from("PI_ETHUSD.KRAKEN"))
            .raw_symbol(Symbol::new("PI_ETHUSD"))
            .base_currency(Currency::ETH())
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::ETH())
            .is_inverse(true)
            .price_precision(1)
            .size_precision(0)
            .price_increment(Price::from("0.1"))
            .size_increment(Quantity::from("1"))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap(),
    )
}

#[allow(dead_code)]
fn create_test_futures_instrument() -> InstrumentAny {
    let instrument_id = InstrumentId::from("PF_XBTUSD.KRAKEN");
    let raw_symbol = Symbol::new("PF_XBTUSD");
    let btc = Currency::BTC();
    let usd = Currency::USD();

    // price_precision must match price_increment.precision (0 for "1")
    // size_precision must match size_increment.precision (4 for "0.0001")
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(instrument_id)
            .raw_symbol(raw_symbol)
            .base_currency(btc)
            .quote_currency(usd)
            .settlement_currency(usd)
            .is_inverse(false)
            // price_precision (matches "1" increment)
            .price_precision(0)
            // size_precision (matches "0.0001" increment)
            .size_precision(4)
            .price_increment(Price::from("1"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap(),
    )
}

fn manifest_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn load_test_data(filename: &str) -> Value {
    let path = manifest_path().join("test_data").join(filename);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("Failed to load test data from {}: {e}", path.display()));
    serde_json::from_str(&content)
        .unwrap_or_else(|e| panic!("Failed to parse test data from {}: {e}", path.display()))
}

fn has_auth_headers(headers: &HeaderMap) -> bool {
    headers.contains_key("API-Key") && headers.contains_key("API-Sign")
}

async fn mock_server_time() -> Response {
    let data = load_test_data("http_server_time.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_system_status() -> Response {
    let data = load_test_data("http_system_status.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_asset_pairs(aclass_base: Option<&str>, state: Arc<TestServerState>) -> Response {
    state
        .spot_asset_pairs_request_count
        .fetch_add(1, Ordering::Relaxed);

    if state.spot_asset_pairs_empty.load(Ordering::Relaxed) {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"error":[],"result":{}}"#))
            .unwrap();
    }

    let filename = match aclass_base {
        Some("tokenized_asset") => "http_asset_pairs_tokenized.json",
        _ => "http_asset_pairs.json",
    };

    let mut data = load_test_data(filename);

    if aclass_base != Some("tokenized_asset")
        && state.spot_asset_pairs_legacy.load(Ordering::Relaxed)
    {
        // Kraken keys this pair XXBTZEUR while OpenOrders and TradesHistory spell it XBTEUR.
        let mut legacy = data["result"]["XBTUSDT"].clone();
        legacy["altname"] = serde_json::json!("XBTEUR");
        legacy["wsname"] = serde_json::json!("XBT/EUR");
        legacy["base"] = serde_json::json!("XXBT");
        legacy["quote"] = serde_json::json!("ZEUR");
        data["result"]["XXBTZEUR"] = legacy;
    }

    if aclass_base == Some("tokenized_asset")
        && state
            .spot_asset_pairs_tokenized_duplicate
            .load(Ordering::Relaxed)
    {
        let duplicate = data["result"]["AAPLxUSD"].clone();
        data["result"]["AAPLSPVUSD"] = duplicate;
    }

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_ticker() -> Response {
    let data = load_test_data("http_ticker.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_ohlc(
    Query(params): Query<HashMap<String, String>>,
    state: Arc<TestServerState>,
) -> Response {
    let since: Option<i64> = params.get("since").and_then(|v| v.parse().ok());
    *state.last_ohlc_query.lock().await = Some(params);
    let mut data = load_test_data("http_ohlc.json");

    // Kraken returns the entries which open at or after `since`
    if let Some(since) = since {
        data["result"]["XBTUSDT"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row[0].as_i64().unwrap() >= since);
    }

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_order_book() -> Response {
    let data = load_test_data("http_order_book.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

#[derive(Debug)]
enum TradeRefillFailure {
    Forbidden,
    Hanging(tokio::sync::Notify),
}

impl TradeRefillFailure {
    async fn respond(&self) -> Response {
        match self {
            Self::Forbidden => Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap(),
            Self::Hanging(entered) => {
                entered.notify_one();
                std::future::pending().await
            }
        }
    }
}

async fn mock_trades(
    Query(params): Query<HashMap<String, String>>,
    state: Arc<TestServerState>,
) -> Response {
    let since = params.get("since").cloned().unwrap_or_default();
    *state.last_trades_query.lock().await = Some(params);

    if state.trades_requests.fetch_add(1, Ordering::Relaxed) > 0
        && let Some(failure) = state.trade_refill_failure.get()
    {
        return failure.respond().await;
    }

    let data = match state.spot_trades_pages.lock().await.get(&since) {
        Some(json) => serde_json::from_str(json).unwrap(),
        None => load_test_data("http_trades.json"),
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_websockets_token(headers: HeaderMap) -> Response {
    if !has_auth_headers(&headers) {
        let error_response = r#"{"error":["EAPI:Invalid key"]}"#;
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("content-type", "application/json")
            .body(Body::from(error_response))
            .unwrap();
    }

    let response = r#"{
        "error": [],
        "result": {
            "token": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "expires": 900
        }
    }"#;

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(response))
        .unwrap()
}

async fn mock_rate_limit_error() -> Response {
    let error_response = r#"{"error":["EAPI:Rate limit exceeded"]}"#;
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", "application/json")
        .body(Body::from(error_response))
        .unwrap()
}

async fn mock_futures_instruments(state: Arc<TestServerState>) -> Response {
    state
        .futures_instruments_request_count
        .fetch_add(1, Ordering::Relaxed);

    if state.futures_instruments_empty.load(Ordering::Relaxed) {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"result":"success","instruments":[]}"#))
            .unwrap();
    }

    let mut data = load_test_data("http_futures_instruments.json");
    if state
        .futures_instruments_over_precision
        .load(Ordering::Relaxed)
    {
        let instrument = data["instruments"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|instrument| instrument["symbol"] == "PF_PEPEUSD")
            .unwrap();
        let tick_size = format!("0.{}1", "0".repeat(usize::from(FIXED_PRECISION)));
        instrument["tickSize"] = serde_json::from_str(&tick_size).unwrap();
    } else if !cfg!(feature = "high-precision") {
        data["instruments"]
            .as_array_mut()
            .unwrap()
            .retain(|instrument| instrument["symbol"] != "PF_PEPEUSD");
    }

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_tickers() -> Response {
    let data = load_test_data("http_futures_tickers.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_candles(req: Request, state: Arc<TestServerState>) -> Response {
    let Query(params) =
        Query::<HashMap<String, String>>::try_from_uri(req.uri()).unwrap_or_default();
    let from: Option<i64> = params.get("from").and_then(|v| v.parse().ok());
    *state.last_candles_query.lock().await = Some(params);
    let path = req.uri().path();
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() >= 6 {
        let tick_type = parts[4];
        let filename = match tick_type {
            "trade" => "http_futures_candles_trade.json",
            "mark" => "http_futures_candles_mark.json",
            "spot" => "http_futures_candles_spot.json",
            _ => "http_futures_candles_trade.json",
        };

        let mut data = match state.futures_candles_json.lock().await.as_deref() {
            Some(json) => serde_json::from_str(json).unwrap(),
            None => load_test_data(filename),
        };

        // Kraken returns the candles which open at or after `from`
        if let Some(from) = from {
            data["candles"]
                .as_array_mut()
                .unwrap()
                .retain(|candle| candle["time"].as_i64().unwrap() >= from * 1_000);
        }

        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(data.to_string()))
            .unwrap()
    } else {
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("Invalid candles path"))
            .unwrap()
    }
}

async fn mock_open_orders(state: Arc<TestServerState>) -> Response {
    let count = state.open_orders_count.fetch_add(1, Ordering::SeqCst) + 1;
    let limit = state.rate_limit_after.load(Ordering::SeqCst);
    if count > limit {
        return mock_rate_limit_error().await;
    }

    if let Some(json) = state.open_orders_json.lock().await.clone() {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(json))
            .unwrap();
    }

    let data = load_test_data("http_open_orders.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_closed_orders(state: Arc<TestServerState>) -> Response {
    {
        let mut guard = state.closed_orders_json.lock().await;
        if let Some(json) = guard.take() {
            // Serve the override once, then empty pages so the caller's pagination terminates.
            *guard = Some(r#"{"error":[],"result":{"closed":{},"count":0}}"#.to_string());
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(json))
                .unwrap();
        }
    }

    let data = load_test_data("http_closed_orders.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_trades_history(state: Arc<TestServerState>) -> Response {
    {
        let mut guard = state.trades_history_json.lock().await;
        if let Some(json) = guard.take() {
            // Serve the override once, then empty pages so the caller's pagination terminates.
            *guard = Some(r#"{"error":[],"result":{"trades":{},"count":0}}"#.to_string());
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(json))
                .unwrap();
        }
    }

    let data = load_test_data("http_trades_history.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_open_orders() -> Response {
    let data = load_test_data("http_futures_open_orders.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_order_events() -> Response {
    let data = load_test_data("http_futures_order_events.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_fills() -> Response {
    let data = load_test_data("http_futures_fills.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_open_positions() -> Response {
    let data = load_test_data("http_futures_open_positions.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

// Order Execution Mock Handlers

async fn mock_add_order_spot() -> Response {
    let data = load_test_data("http_add_order_spot.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_cancel_order_spot() -> Response {
    let data = load_test_data("http_cancel_order_spot.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_send_order_futures() -> Response {
    let data = load_test_data("http_send_order_futures.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_cancel_order_futures() -> Response {
    let data = load_test_data("http_cancel_order_futures.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_public_executions(req: Request, state: &TestServerState) -> Response {
    let params = Query::<HashMap<String, String>>::try_from_uri(req.uri()).map_or_default(|q| q.0);
    let token = params.get("continuation_token");
    let failure = state.trade_refill_failure.get();

    if token.is_some()
        && let Some(failure) = failure
    {
        return failure.respond().await;
    }

    let mut data = load_test_data("http_futures_public_executions.json");
    data["continuationToken"] = serde_json::Value::Null;
    let elements = data["elements"].as_array_mut().unwrap();

    if failure.is_some() {
        // Leave one eligible trade on the first page after filtering out the oldest.
        let time = elements[1]["timestamp"].as_i64().unwrap() + 1;
        elements[1]["timestamp"] = time.into();
        elements[1]["event"]["Execution"]["execution"]["timestamp"] = time.into();
    }

    let param = |name: &str| params.get(name).and_then(|v| v.parse::<i64>().ok());

    // Kraken returns the executions at or after `since` and before `before`. The fixture is
    // newest-first
    let since = param("since").unwrap_or(i64::MIN);
    let before = param("before").unwrap_or(i64::MAX);
    elements.retain(|element| {
        let time = element["timestamp"].as_i64().unwrap();
        time >= since && time < before
    });

    if params.get("sort").map(String::as_str) == Some("asc") {
        elements.reverse();
    }

    let mut response = Response::builder().status(StatusCode::OK);

    if let Some(page) = *state.futures_executions_page.lock().await {
        if token.is_some_and(|value| value == "next+/=") {
            elements.drain(..page);
        }

        if elements.len() > page {
            elements.truncate(page);
            response = response.header("Next-Continuation-Token", "next+/=");
        }
    }

    state
        .futures_executions_requests
        .fetch_add(1, Ordering::Relaxed);
    *state.last_executions_query.lock().await = Some(params);

    response
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_orderbook() -> Response {
    let data = load_test_data("http_futures_orderbook.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_futures_historical_funding_rates(state: &TestServerState) -> Response {
    let mut data = load_test_data("http_futures_historical_funding_rates.json");
    if state.invalid_funding_time.load(Ordering::Relaxed) {
        data["rates"][0]["timestamp"] = serde_json::json!("invalid");
    }

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

async fn mock_handler(req: Request, state: Arc<TestServerState>) -> Response {
    let path = req.uri().path();
    if path.starts_with("/derivatives/api/v3/") || path.starts_with("/derivatives/api/v4/") {
        // Strip query string for matching (some endpoints embed params in the path)
        let match_path = path.split('?').next().unwrap_or(path);
        return match match_path {
            "/derivatives/api/v3/instruments" => mock_futures_instruments(state.clone()).await,
            "/derivatives/api/v3/tickers" => mock_futures_tickers().await,
            "/derivatives/api/v3/fills" => mock_futures_fills().await,
            "/derivatives/api/v3/openpositions" => mock_futures_open_positions().await,
            "/derivatives/api/v3/openorders" => mock_futures_open_orders().await,
            "/derivatives/api/v3/sendorder" => mock_send_order_futures().await,
            "/derivatives/api/v3/cancelorder" => mock_cancel_order_futures().await,
            "/derivatives/api/v3/editorder" => mock_cancel_order_futures().await,
            "/derivatives/api/v3/batchorder" => mock_batch_order_futures().await,
            "/derivatives/api/v3/cancelallorders" => mock_cancel_order_futures().await,
            "/derivatives/api/v3/orderbook" => mock_futures_orderbook().await,
            "/derivatives/api/v4/historicalfundingrates" => {
                mock_futures_historical_funding_rates(&state).await
            }
            _ => Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from("Futures endpoint not found"))
                .unwrap(),
        };
    }

    if path.starts_with("/api/history/v3/") {
        return match path {
            p if p.starts_with("/api/history/v3/orders") => mock_futures_order_events().await,
            p if p.contains("/market/") && p.contains("/executions") => {
                mock_futures_public_executions(req, &state).await
            }
            _ => Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from("Futures history endpoint not found"))
                .unwrap(),
        };
    }

    if path.starts_with("/api/charts/v1/") {
        return mock_futures_candles(req, state.clone()).await;
    }

    mock_spot_handler(req, state).await
}

async fn mock_spot_handler(req: Request, state: Arc<TestServerState>) -> Response {
    match req.uri().path() {
        "/0/public/Time" => mock_server_time().await,
        "/0/public/SystemStatus" => mock_system_status().await,
        "/0/public/AssetPairs" => {
            let query =
                Query::<HashMap<String, String>>::try_from_uri(req.uri()).unwrap_or_default();
            let aclass_base = query.get("aclass_base").map(|s| s.as_str());
            mock_asset_pairs(aclass_base, state.clone()).await
        }
        "/0/public/Ticker" => mock_ticker().await,
        "/0/public/OHLC" => {
            let query =
                Query::<HashMap<String, String>>::try_from_uri(req.uri()).unwrap_or_default();
            mock_ohlc(query, state.clone()).await
        }
        "/0/public/Depth" => mock_order_book().await,
        "/0/public/Trades" => {
            let query =
                Query::<HashMap<String, String>>::try_from_uri(req.uri()).unwrap_or_default();
            mock_trades(query, state.clone()).await
        }
        "/0/private/GetWebSocketsToken" => mock_websockets_token(req.headers().clone()).await,
        "/0/private/Balance" => mock_spot_balance().await,
        "/0/private/BalanceEx" => {
            if let Some(json) = state.balance_ex_json.lock().await.clone() {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(json))
                    .unwrap()
            } else {
                mock_spot_balance_ex().await
            }
        }
        "/0/private/TradeBalance" => {
            let body_bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                .await
                .unwrap_or_default();
            let body_str = String::from_utf8_lossy(&body_bytes).into_owned();
            *state.last_trade_balance_body.lock().await = Some(body_str);

            if state.trade_balance_error.load(Ordering::Relaxed) {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"error":["EAPI:Invalid key"],"result":{}}"#))
                    .unwrap()
            } else if let Some(json) = state.trade_balance_json.lock().await.clone() {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(json))
                    .unwrap()
            } else {
                mock_spot_trade_balance().await
            }
        }
        "/0/private/TradeVolume" => mock_spot_trade_volume(req, state.clone()).await,
        "/0/private/OpenPositions" => {
            if state.open_positions_empty.load(Ordering::Relaxed) {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"error":[],"result":{}}"#))
                    .unwrap()
            } else if let Some(json) = state.open_positions_json.lock().await.clone() {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(json))
                    .unwrap()
            } else {
                mock_spot_open_positions().await
            }
        }
        "/0/private/OpenOrders" => mock_open_orders(state.clone()).await,
        "/0/private/ClosedOrders" => mock_closed_orders(state.clone()).await,
        "/0/private/TradesHistory" => mock_trades_history(state.clone()).await,
        "/0/private/AddOrder" => {
            state.add_order_calls.fetch_add(1, Ordering::Relaxed);
            mock_add_order_spot().await
        }
        "/0/private/AddOrderBatch" => {
            state.add_order_batch_calls.fetch_add(1, Ordering::Relaxed);
            mock_add_order_batch_spot().await
        }
        "/0/private/CancelOrder" => mock_cancel_order_spot().await,
        "/0/private/CancelAll" => mock_cancel_order_spot().await,
        "/0/private/EditOrder" => mock_add_order_spot().await,
        "/0/test/rate_limit" => mock_rate_limit_error().await,
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("Not found"))
            .unwrap(),
    }
}

async fn mock_batch_order_futures() -> Response {
    let response = r#"{
        "result": "success",
        "serverTime": "2024-01-01T00:00:00.000Z",
        "batchStatus": [
            {"status": "edited", "order_id": "batch-edit-1"},
            {"status": "insufficientAvailableFunds", "order_id": "batch-edit-2"}
        ]
    }"#;

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(response))
        .unwrap()
}

async fn mock_add_order_batch_spot() -> Response {
    let response = r#"{
        "error": [],
        "result": {
            "orders": [
                {"txid": "batch-spot-1"},
                {"error": "EOrder:Post only order"}
            ]
        }
    }"#;

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(response))
        .unwrap()
}

async fn mock_spot_balance() -> Response {
    let data = std::fs::read_to_string("test_data/http_spot_balance.json").unwrap_or_else(|_| {
        r#"{"error":[],"result":{"ZUSD":"10000.00","XXBT":"0.5","ETH":"2.0"}}"#.to_string()
    });

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap()
}

async fn mock_spot_balance_ex() -> Response {
    let data = std::fs::read_to_string("test_data/http_spot_balance_ex.json")
        .expect("Failed to load http_spot_balance_ex.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap()
}

async fn mock_spot_trade_balance() -> Response {
    let data = std::fs::read_to_string("test_data/http_spot_trade_balance.json")
        .expect("Failed to load http_spot_trade_balance.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap()
}

async fn mock_spot_trade_volume(req: Request, state: Arc<TestServerState>) -> Response {
    state
        .trade_volume_request_count
        .fetch_add(1, Ordering::Relaxed);

    if !has_auth_headers(req.headers()) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::from("Missing authentication headers"))
            .unwrap();
    }

    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    state.trade_volume_bodies.lock().await.push(body.clone());

    if state
        .trade_volume_failures_remaining
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("Temporary server error"))
            .unwrap();
    }

    // Kraken signals API errors with HTTP 200 and a populated `error` array.
    if state.trade_volume_api_error.load(Ordering::Relaxed) {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"error":["EGeneral:Permission denied"]}"#))
            .unwrap();
    }

    let result = if let Some(pairs) = body["pair"].as_array() {
        let mut fees = serde_json::Map::new();
        let mut fees_maker = serde_json::Map::new();
        let omitted_fee = state.trade_volume_omitted_fee.lock().await.clone();
        let omitted_maker_fee = state.trade_volume_omitted_maker_fee.lock().await.clone();

        for pair in pairs {
            let asset = pair["asset"].as_str().unwrap();
            let fee_key = match asset {
                "AAPL/USD" => "AAPLZUSD.EQ",
                _ => asset,
            };

            if omitted_fee.as_deref() == Some(fee_key) {
                continue;
            }

            fees.insert(fee_key.to_string(), serde_json::json!({"fee": "0.1900"}));
            if omitted_maker_fee.as_deref() != Some(fee_key) {
                fees_maker.insert(fee_key.to_string(), serde_json::json!({"fee": "0.0300"}));
            }
        }

        serde_json::json!({
            "error": [],
            "result": {"fees": fees, "fees_maker": fees_maker}
        })
    } else {
        // Mirror the array form: one fee entry per requested pair, same rates as before.
        let mut fees = serde_json::Map::new();
        let mut fees_maker = serde_json::Map::new();

        for pair in body["pair"].as_str().unwrap_or("XBTUSDT").split(',') {
            fees.insert(pair.to_string(), serde_json::json!({"fee": "0.2900"}));
            fees_maker.insert(pair.to_string(), serde_json::json!({"fee": "0.1700"}));
        }

        serde_json::json!({
            "error": [],
            "result": {"fees": fees, "fees_maker": fees_maker}
        })
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(result.to_string()))
        .unwrap()
}

async fn mock_spot_open_positions() -> Response {
    let data = std::fs::read_to_string("test_data/http_spot_open_positions.json")
        .expect("Failed to load http_spot_open_positions.json");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap()
}

fn create_router(state: Arc<TestServerState>) -> Router {
    Router::new().fallback(move |req| {
        let state = state.clone();
        async move { mock_handler(req, state).await }
    })
}

async fn start_test_server() -> (SocketAddr, Arc<TestServerState>) {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    (addr, state)
}

fn instrument_response(events: &[DataEvent]) -> Option<&InstrumentResponse> {
    events.iter().find_map(|event| match event {
        DataEvent::Response(DataResponse::Instrument(response)) => Some(response.as_ref()),
        _ => None,
    })
}

fn create_data_config(addr: SocketAddr, product_type: KrakenProductType) -> KrakenDataClientConfig {
    KrakenDataClientConfig {
        product_type,
        environment: KrakenEnvironment::Live,
        base_url: Some(format!("http://{addr}")),
        ws_public_url: Some(format!("ws://{addr}/ws-public")),
        ws_private_url: Some(format!("ws://{addr}/ws-private")),
        ws_l3_url: Some(format!("ws://{addr}/ws-l3")),
        timeout_secs: 10,
        max_requests_per_second: Some(5),
        ..KrakenDataClientConfig::default()
    }
}

#[rstest]
#[tokio::test]
async fn test_spot_data_client_request_instrument_refetches_when_cached() {
    let (addr, state) = start_test_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = KrakenSpotDataClient::new(
        *KRAKEN_CLIENT_ID,
        create_data_config(addr, KrakenProductType::Spot),
    )
    .expect("Kraken spot data client");
    let instrument_id = InstrumentId::from("BTC/USDT.KRAKEN");

    let first_request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*KRAKEN_CLIENT_ID),
            first_request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("first request_instrument");

    wait_until_async(
        || async {
            state.spot_asset_pairs_request_count.load(Ordering::Relaxed) >= 1 && !rx.is_empty()
        },
        Duration::from_secs(5),
    )
    .await;

    let events = drain_data_events(&mut rx, Duration::from_millis(200)).await;
    let response = instrument_response(&events).expect("instrument response");
    assert_eq!(response.correlation_id, first_request_id);
    assert_eq!(response.client_id, *KRAKEN_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);

    let count_after_first = state.spot_asset_pairs_request_count.load(Ordering::Relaxed);
    state.spot_asset_pairs_empty.store(true, Ordering::Relaxed);

    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*KRAKEN_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("second request_instrument");

    wait_until_async(
        || async {
            state.spot_asset_pairs_request_count.load(Ordering::Relaxed) > count_after_first
        },
        Duration::from_secs(5),
    )
    .await;

    let events = drain_data_events(&mut rx, Duration::from_millis(300)).await;
    assert!(
        instrument_response(&events).is_none(),
        "request_instrument must not emit a stale cached response when Kraken Spot returns no instruments; events were: {events:?}",
    );
}

#[rstest]
#[case::newer_response(false)]
#[case::reset_during_fetch(true)]
#[tokio::test]
async fn test_spot_data_client_rejects_late_instrument_updates(#[case] reset: bool) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_server = Arc::clone(&entered);
    let release_server = Arc::clone(&release);
    let calls = Arc::new(AtomicUsize::new(0));

    let router = Router::new().route(
        "/0/public/AssetPairs",
        axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
            let entered = Arc::clone(&entered_server);
            let release = Arc::clone(&release_server);
            let calls = Arc::clone(&calls);

            async move {
                if params.get("aclass_base").map(String::as_str) == Some("tokenized_asset") {
                    return axum::Json(serde_json::json!({"error": [], "result": {}}));
                }

                let mut payload = load_test_data("http_asset_pairs.json");
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    payload["result"]["XBTUSDT"]["tick_size"] = serde_json::json!("1");
                    entered.notify_one();
                    release.notified().await;
                }

                axum::Json(payload)
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let mut client = KrakenSpotDataClient::new(
        *KRAKEN_CLIENT_ID,
        create_data_config(addr, KrakenProductType::Spot),
    )
    .unwrap();
    let id = InstrumentId::from("BTC/USDT.KRAKEN");

    let request = |request_id| {
        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                Some(*KRAKEN_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    };

    let older = UUID4::new();
    request(older);
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    if reset {
        client.reset().unwrap();
        release.notify_one();
        client.disconnect().await.unwrap();
        assert_eq!(client.get_instrument(&id), None);
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        server.abort();
        return;
    }

    let newer = UUID4::new();
    request(newer);
    let events = collect_data_events_until_response(&mut rx, newer, Duration::from_secs(5)).await;
    let latest = instrument_response(&events).unwrap();
    release.notify_one();
    let events = collect_data_events_until_response(&mut rx, older, Duration::from_secs(5)).await;
    let stale = instrument_response(&events).unwrap();
    let cached = client.get_instrument(&id).unwrap();

    assert_eq!(latest.data.price_increment(), Price::from("0.1"));
    assert_eq!(stale.data.price_increment(), Price::from("1"));
    assert_eq!(events.len(), 1);
    assert_eq!(cached.ts_init(), latest.data.ts_init());
    assert_eq!(cached.price_increment(), latest.data.price_increment());
    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_futures_data_client_request_instrument_refetches_when_cached() {
    let (addr, state) = start_test_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = KrakenFuturesDataClient::new(
        *KRAKEN_CLIENT_ID,
        create_data_config(addr, KrakenProductType::Futures),
    )
    .expect("Kraken futures data client");
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");

    let first_request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*KRAKEN_CLIENT_ID),
            first_request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("first request_instrument");

    wait_until_async(
        || async {
            state
                .futures_instruments_request_count
                .load(Ordering::Relaxed)
                >= 1
                && !rx.is_empty()
        },
        Duration::from_secs(5),
    )
    .await;

    let events = drain_data_events(&mut rx, Duration::from_millis(200)).await;
    let response = instrument_response(&events).expect("instrument response");
    assert_eq!(response.correlation_id, first_request_id);
    assert_eq!(response.client_id, *KRAKEN_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);

    state
        .futures_instruments_empty
        .store(true, Ordering::Relaxed);

    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*KRAKEN_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("second request_instrument");

    wait_until_async(
        || async {
            state
                .futures_instruments_request_count
                .load(Ordering::Relaxed)
                >= 2
        },
        Duration::from_secs(5),
    )
    .await;

    let events = drain_data_events(&mut rx, Duration::from_millis(300)).await;
    assert!(
        instrument_response(&events).is_none(),
        "request_instrument must not emit a stale cached response when Kraken Futures returns no instruments; events were: {events:?}",
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_data_client_does_not_cache_partial_catalog() {
    let (addr, state) = start_test_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = KrakenFuturesDataClient::new(
        *KRAKEN_CLIENT_ID,
        create_data_config(addr, KrakenProductType::Futures),
    )
    .expect("Kraken futures data client");
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");

    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*KRAKEN_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("initial request_instrument");

    wait_until_async(
        || async {
            state
                .futures_instruments_request_count
                .load(Ordering::Relaxed)
                >= 1
                && !rx.is_empty()
        },
        Duration::from_secs(5),
    )
    .await;

    let events = drain_data_events(&mut rx, Duration::from_millis(200)).await;
    assert!(instrument_response(&events).is_some());
    let cached_count = client.instruments().len();
    let cached_ts_init = client.get_instrument(&instrument_id).unwrap().ts_init();

    state
        .futures_instruments_over_precision
        .store(true, Ordering::Relaxed);
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*KRAKEN_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("mixed-catalog request_instrument");

    wait_until_async(
        || async {
            state
                .futures_instruments_request_count
                .load(Ordering::Relaxed)
                >= 2
        },
        Duration::from_secs(5),
    )
    .await;

    let events = drain_data_events(&mut rx, Duration::from_millis(300)).await;
    let cached = client.instruments();
    assert!(
        instrument_response(&events).is_none(),
        "failed catalog must not emit an instrument response; events were: {events:?}",
    );
    assert_eq!(cached.len(), cached_count);
    assert_eq!(
        client.get_instrument(&instrument_id).unwrap().ts_init(),
        cached_ts_init
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_server_time() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_server_time().await;
    assert!(result.is_ok(), "Failed to get server time: {result:?}");

    let server_time = result.unwrap();
    assert!(server_time.unixtime > 0);
    assert!(!server_time.rfc1123.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_system_status() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_system_status().await;
    assert!(result.is_ok(), "Failed to get system status: {result:?}");

    let status = result.unwrap();
    assert!(!status.timestamp.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_asset_pairs() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_asset_pairs(None, None).await;
    assert!(result.is_ok(), "Failed to get asset pairs: {result:?}");

    let pairs = result.unwrap();
    assert!(!pairs.is_empty());
    assert!(pairs.contains_key("XBTUSDT"));
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_asset_pairs_tokenized() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_asset_pairs(None, Some("tokenized_asset")).await;
    assert!(
        result.is_ok(),
        "Failed to get tokenized asset pairs: {result:?}"
    );

    let pairs = result.unwrap();
    assert!(!pairs.is_empty());
    assert!(pairs.contains_key("AAPLxUSD"));
}

#[rstest]
#[case::canonical_only(false)]
#[case::with_legacy_alias(true)]
#[tokio::test]
async fn test_spot_domain_request_instruments(#[case] duplicate_tokenized_pair: bool) {
    let state = Arc::new(TestServerState::default());
    state
        .spot_asset_pairs_tokenized_duplicate
        .store(duplicate_tokenized_pair, Ordering::Relaxed);
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.request_instruments(None).await;
    assert!(result.is_ok(), "Failed to request instruments: {result:?}");

    let instruments = result.unwrap();
    let currency_pair = instruments
        .iter()
        .find(|instrument| instrument.raw_symbol().as_str() == "XBTUSDT")
        .expect("XBTUSDT instrument");
    let tokenized = instruments
        .iter()
        .find(|instrument| instrument.raw_symbol().as_str() == "AAPLxUSD")
        .expect("AAPLxUSD instrument");

    assert!(matches!(currency_pair, InstrumentAny::CurrencyPair(_)));
    assert!(matches!(tokenized, InstrumentAny::TokenizedAsset(_)));
    assert_eq!(
        tokenized
            .info()
            .and_then(|info| info.get_str("kraken_altname")),
        duplicate_tokenized_pair.then_some("AAPLSPVUSD"),
    );
    assert_eq!(
        instruments
            .iter()
            .filter(|row| row.id() == tokenized.id())
            .count(),
        1,
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_request_instrument_statuses() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let statuses = client.request_instrument_statuses(None).await.unwrap();

    assert_eq!(
        statuses.get(&InstrumentId::from("BTC/USDT.KRAKEN")),
        Some(&MarketStatusAction::Trading),
    );
    assert_eq!(
        statuses.get(&InstrumentId::from("AAPLx/USD.KRAKEN")),
        Some(&MarketStatusAction::Trading),
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_ticker() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_ticker(vec!["XBTUSDT".to_string()], None).await;
    assert!(result.is_ok(), "Failed to get ticker: {result:?}");

    let ticker = result.unwrap();
    assert!(ticker.contains_key("XBTUSDT"));
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_book_depth() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_book_depth("XBTUSDT", None, None).await;
    assert!(result.is_ok(), "Failed to get book depth: {result:?}");

    let book = result.unwrap();
    assert!(book.contains_key("XBTUSDT"));
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_trades() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_trades("XBTUSDT", None, None).await;
    assert!(result.is_ok(), "Failed to get trades: {result:?}");

    let response = result.unwrap();
    assert!(!response.data.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_ohlc() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_ohlc("XBTUSDT", Some(60), None, None).await;
    assert!(result.is_ok(), "Failed to get OHLC: {result:?}");

    let response = result.unwrap();
    assert!(!response.data.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_trades_with_since() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let since = "1234567890".to_string();
    let result = client
        .get_trades("XBTUSDT", Some(since.clone()), None)
        .await;
    assert!(
        result.is_ok(),
        "Failed to get trades with since: {result:?}"
    );

    let query = state.last_trades_query.lock().await;
    assert!(query.is_some());
    let params = query.as_ref().unwrap();
    assert_eq!(params.get("since"), Some(&since));
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_ohlc_with_interval() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_ohlc("XBTUSDT", Some(60), None, None).await;
    assert!(
        result.is_ok(),
        "Failed to get OHLC with interval: {result:?}"
    );

    let query = state.last_ohlc_query.lock().await;
    assert!(query.is_some());
    let params = query.as_ref().unwrap();
    assert_eq!(params.get("interval"), Some(&"60".to_string()));
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_websockets_token_requires_credentials() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    // Client without credentials
    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_websockets_token().await;
    assert!(result.is_err());
    assert!(
        matches!(result, Err(e) if e.to_string().contains("credentials")),
        "Expected authentication error"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_websockets_token_with_credentials() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    // Client with credentials (API secret must be base64-encoded)
    let client = KrakenSpotRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "dGVzdF9hcGlfc2VjcmV0X2Jhc2U2NA==".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_websockets_token().await;
    assert!(result.is_ok(), "Failed to get websockets token: {result:?}");

    let token = result.unwrap();
    assert_eq!(
        token.token.expose_secret(),
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    );
    assert_eq!(token.expires, 900);
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_request_trades_missing_cached_instrument_returns_parse_error() {
    let client =
        KrakenSpotHttpClient::new(KrakenEnvironment::Live, None, 10, None, None, None, None, 5)
            .unwrap();

    let instrument_id = InstrumentId::from("UNKNOWN.KRAKEN");
    let result = client.request_trades(instrument_id, None, None, None).await;
    match result {
        Err(KrakenHttpError::ParseError(message)) => {
            assert_eq!(message, format!("{INSTRUMENT_NOT_FOUND}: {instrument_id}"));
        }
        other => panic!("Expected parse error, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_request_trades() {
    let (addr, _state) = start_test_server().await;
    let client = load_spot_client(addr).await;
    let instrument_id = InstrumentId::from("BTC/USDT.KRAKEN");

    let result = client.request_trades(instrument_id, None, None, None).await;
    assert!(result.is_ok(), "Failed to request trades: {result:?}");

    let all = result.unwrap();
    assert!(!all.is_empty());

    let limited = client
        .request_trades(instrument_id, None, None, Some(3))
        .await
        .unwrap();
    assert_eq!(limited.len(), 3);
    assert_eq!(limited, all[all.len() - 3..]);

    // Rows carry their own time, so a past `end` keeps them in the response window
    let end = Timestamp::from_second(1_762_795_480).unwrap();
    let past = client
        .request_trades(instrument_id, None, Some(end), None)
        .await
        .unwrap();
    assert_eq!(past.len(), 4);
    assert!(past.iter().all(|t| t.ts_init == t.ts_event));
    assert!(past[3].ts_init <= UnixNanos::from(1_762_795_480_000_000_000));
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_request_bars() {
    let (addr, _state) = start_test_server().await;
    let client = load_spot_client(addr).await;
    let bar_type = BarType::from("BTC/USDT.KRAKEN-1-MINUTE-LAST-INTERNAL");

    let end = Timestamp::from_second(1_762_777_140).unwrap();
    let result = client.request_bars(bar_type, None, Some(end), None).await;
    assert!(result.is_ok(), "Failed to request bars: {result:?}");

    let bars = result.unwrap();
    let times: Vec<_> = bars
        .iter()
        .map(|b| (b.ts_event.as_u64(), b.ts_init.as_u64()))
        .collect();
    let expected = bar_rows(&[1_762_777_020, 1_762_777_080], 60);
    assert_eq!(times, expected);
}

async fn load_spot_client(addr: SocketAddr) -> KrakenSpotHttpClient {
    let client = KrakenSpotHttpClient::new(
        KrakenEnvironment::Live,
        Some(format!("http://{addr}")),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();
    let instruments = client.request_instruments(None).await.unwrap();
    client.cache_instruments(&instruments);
    client
}

async fn load_futures_client(addr: SocketAddr) -> KrakenFuturesHttpClient {
    let client = KrakenFuturesHttpClient::new(
        KrakenEnvironment::Live,
        Some(format!("http://{addr}")),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();
    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);
    client
}

fn timestamp(nanos: u64) -> Timestamp {
    Timestamp::from_nanosecond(i128::from(nanos)).unwrap()
}

fn trim_trades_response(
    instrument_id: InstrumentId,
    trades: Vec<TradeTick>,
    start: Option<u64>,
    end: Option<u64>,
) -> Vec<(String, u64, u64)> {
    let mut response = DataResponse::Trades(TradesResponse::new(
        UUID4::new(),
        *KRAKEN_CLIENT_ID,
        instrument_id,
        trades,
        start.map(UnixNanos::from),
        end.map(UnixNanos::from),
        UnixNanos::default(),
        None,
    ));
    response.trim_to_bounds();

    let DataResponse::Trades(response) = response else {
        unreachable!();
    };

    response
        .data
        .iter()
        .map(|t| {
            (
                t.trade_id.to_string(),
                t.ts_event.as_u64(),
                t.ts_init.as_u64(),
            )
        })
        .collect()
}

/// Returns the `(ts_event, ts_init)` rows left after the data engine trims the response.
fn trim_bars_response(
    bar_type: BarType,
    bars: Vec<Bar>,
    start: Option<u64>,
    end: Option<u64>,
) -> Vec<(u64, u64)> {
    let mut response = DataResponse::Bars(BarsResponse::new(
        UUID4::new(),
        *KRAKEN_CLIENT_ID,
        bar_type,
        bars,
        start.map(UnixNanos::from),
        end.map(UnixNanos::from),
        UnixNanos::default(),
        None,
    ));
    response.trim_to_bounds();

    let DataResponse::Bars(response) = response else {
        unreachable!();
    };

    response
        .data
        .iter()
        .map(|bar| (bar.ts_event.as_u64(), bar.ts_init.as_u64()))
        .collect()
}

fn bar_rows(opens: &[u64], interval_secs: u64) -> Vec<(u64, u64)> {
    opens
        .iter()
        .map(|open| (open * 1_000_000_000, (open + interval_secs) * 1_000_000_000))
        .collect()
}

// The fixture holds one-minute candles from 1762777020, and Kraken's `last` (1762820160) leaves the
// row after it still forming
#[rstest]
#[case::end_at_an_open(None, Some(1_762_777_140_000_000_000), Some(1), &[1_762_777_080], None)]
#[case::start_at_a_close(
    Some(1_762_777_080_000_000_000),
    None,
    Some(1),
    &[1_762_777_020],
    Some("1762777020")
)]
#[case::start_past_a_close(
    Some(1_762_777_080_000_000_001),
    None,
    Some(1),
    &[1_762_777_080],
    Some("1762777020")
)]
#[case::start_and_end(
    Some(1_762_777_080_000_000_000),
    Some(1_762_777_200_000_000_000),
    None,
    &[1_762_777_020, 1_762_777_080, 1_762_777_140],
    Some("1762777020")
)]
#[case::latest(None, None, Some(1), &[1_762_820_160], None)]
#[case::start_before_the_forming_candle(
    Some(1_762_820_220_000_000_000),
    None,
    None,
    &[1_762_820_160],
    Some("1762820160")
)]
#[tokio::test]
async fn test_spot_domain_request_bars_selects_by_close(
    #[case] start: Option<u64>,
    #[case] end: Option<u64>,
    #[case] limit: Option<u64>,
    #[case] opens: &[u64],
    #[case] since: Option<&str>,
) {
    let (addr, state) = start_test_server().await;
    let client = load_spot_client(addr).await;
    let bar_type = BarType::from("BTC/USDT.KRAKEN-1-MINUTE-LAST-EXTERNAL");

    let bars = client
        .request_bars(bar_type, start.map(timestamp), end.map(timestamp), limit)
        .await
        .unwrap();

    assert_eq!(
        trim_bars_response(bar_type, bars, start, end),
        bar_rows(opens, 60)
    );
    let query = state.last_ohlc_query.lock().await.clone().unwrap();
    assert_eq!(query.get("since").map(String::as_str), since);
}

// The fixture holds hourly candles opening at 1731715200, 1731718800, and 1731722400
#[rstest]
#[case::end_at_an_open(
    None,
    Some(1_731_722_400_000_000_000),
    Some(1),
    &[1_731_718_800],
    None,
    Some("1731718800")
)]
#[case::end_before_a_close(
    None,
    Some(1_731_722_399_999_999_999),
    Some(1),
    &[1_731_715_200],
    None,
    Some("1731718799")
)]
#[case::start_at_a_close(
    Some(1_731_718_800_000_000_000),
    None,
    Some(1),
    &[1_731_715_200],
    Some("1731715200"),
    None
)]
#[case::start_past_a_close(
    Some(1_731_718_800_000_000_001),
    None,
    Some(1),
    &[1_731_718_800],
    Some("1731715201"),
    None
)]
#[tokio::test]
async fn test_futures_domain_request_bars_selects_by_close(
    #[case] start: Option<u64>,
    #[case] end: Option<u64>,
    #[case] limit: Option<u64>,
    #[case] opens: &[u64],
    #[case] from: Option<&str>,
    #[case] to: Option<&str>,
) {
    let (addr, state) = start_test_server().await;
    let client = load_futures_client(addr).await;
    let bar_type = BarType::from("PI_XBTUSD.KRAKEN-1-HOUR-LAST-EXTERNAL");

    let bars = client
        .request_bars(bar_type, start.map(timestamp), end.map(timestamp), limit)
        .await
        .unwrap();

    assert_eq!(
        trim_bars_response(bar_type, bars, start, end),
        bar_rows(opens, 3_600)
    );
    let query = state.last_candles_query.lock().await.clone().unwrap();
    assert_eq!(query.get("from").map(String::as_str), from);
    assert_eq!(query.get("to").map(String::as_str), to);
}

#[rstest]
#[case::all(4_102_444_800_000, None, &[1_731_715_200, 1_731_718_800])]
#[case::latest(4_102_444_800_000, Some(1), &[1_731_718_800])]
#[case::close_overflow(18_446_744_073_000, Some(1), &[1_731_718_800])]
#[tokio::test]
async fn test_futures_domain_request_bars_drops_incomplete_candles(
    #[case] open_ms: u64,
    #[case] limit: Option<u64>,
    #[case] opens: &[u64],
) {
    let (addr, state) = start_test_server().await;
    let mut candles = load_test_data("http_futures_candles_trade.json");
    candles["candles"][2]["time"] = serde_json::json!(open_ms);
    *state.futures_candles_json.lock().await = Some(candles.to_string());
    let client = load_futures_client(addr).await;
    let bar_type = BarType::from("PI_XBTUSD.KRAKEN-1-HOUR-LAST-EXTERNAL");

    let bars = client
        .request_bars(bar_type, None, None, limit)
        .await
        .unwrap();

    assert_eq!(
        trim_bars_response(bar_type, bars, None, None),
        bar_rows(opens, 3_600)
    );
}

// The fixture holds rates at 1752163200, 1752192000, and 1752220800, oldest first as Kraken sends
#[rstest]
#[case::count_only(None, false, &[1_752_192_000, 1_752_220_800])]
#[case::invalid_time(None, true, &[1_752_192_000, 1_752_220_800])]
#[case::from_start(Some(1_752_163_200_000_000_000), false, &[1_752_163_200, 1_752_192_000])]
#[tokio::test]
async fn test_futures_domain_request_funding_rates_limits_in_time_order(
    #[case] start: Option<u64>,
    #[case] invalid: bool,
    #[case] expected: &[u64],
) {
    let (addr, state) = start_test_server().await;
    state.invalid_funding_time.store(invalid, Ordering::Relaxed);
    let client = load_futures_client(addr).await;
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");

    let rates = client
        .request_funding_rates(instrument_id, start.map(timestamp), None, Some(2))
        .await
        .unwrap();

    let rows: Vec<_> = rates
        .iter()
        .map(|r| (r.ts_event.as_u64(), r.ts_init.as_u64()))
        .collect();
    let expected: Vec<_> = expected
        .iter()
        .map(|secs| (secs * 1_000_000_000, secs * 1_000_000_000))
        .collect();
    assert_eq!(rows, expected);
}

// The fixture holds two executions at 1764206268219 ms and one at 1764206270368 ms
#[rstest]
#[tokio::test]
async fn test_futures_domain_request_trades_filters_before_the_limit() {
    let (addr, _state) = start_test_server().await;
    let client = load_futures_client(addr).await;
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");
    let start = 1_764_206_268_219_000_001;

    let trades = client
        .request_trades(instrument_id, Some(timestamp(start)), None, Some(1))
        .await
        .unwrap();

    let rows = trim_trades_response(instrument_id, trades, Some(start), None);

    assert_eq!(
        rows,
        [(
            "419060e5-869d-41bf-9b6a-33dd7f365d89".to_string(),
            1_764_206_270_368_000_000,
            1_764_206_270_368_000_000,
        )]
    );
}

#[rstest]
#[case::within_millisecond(timestamp(1_764_206_270_368_000_001))]
#[case::beyond_unix_nanos(Timestamp::MAX)]
#[tokio::test]
async fn test_futures_domain_request_trades_skips_refill_for_complete_page(#[case] end: Timestamp) {
    let (addr, state) = start_test_server().await;
    *state.futures_executions_page.lock().await = Some(2);
    let client = load_futures_client(addr).await;
    let trades = client
        .request_trades("PF_ETHUSD.KRAKEN".into(), None, Some(end), Some(2))
        .await
        .unwrap();

    let ids: Vec<_> = trades.iter().map(|t| t.trade_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "553b3f49-d671-4eb4-94c9-db1c447f8a74",
            "419060e5-869d-41bf-9b6a-33dd7f365d89"
        ]
    );
    assert_eq!(state.futures_executions_requests.load(Ordering::Relaxed), 1);
}

// The venue fills a page from the start of the millisecond, so a page of 2 holds only the two
// executions at 1764206268219 ms, which are before a start just past them
#[rstest]
#[case::start_past_the_page(1, None, &["419060e5-869d-41bf-9b6a-33dd7f365d89"], 2)]
#[case::limit_past_the_page(1, Some(1), &["419060e5-869d-41bf-9b6a-33dd7f365d89"], 2)]
#[case::max_limit(1, Some(u64::MAX), &["419060e5-869d-41bf-9b6a-33dd7f365d89"], 2)]
#[case::start_at_the_page(
    0,
    None,
    &["4e9cc105-a3b8-44f9-bde2-c593a419000c", "553b3f49-d671-4eb4-94c9-db1c447f8a74"],
    1
)]
#[tokio::test]
async fn test_futures_domain_request_trades_fills_a_page_cut_by_the_start(
    #[case] nanos_past: u64,
    #[case] limit: Option<u64>,
    #[case] expected: &[&str],
    #[case] requests: usize,
) {
    let (addr, state) = start_test_server().await;
    *state.futures_executions_page.lock().await = Some(2);
    let client = load_futures_client(addr).await;
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");
    let start = 1_764_206_268_219_000_000 + nanos_past;

    let trades = client
        .request_trades(instrument_id, Some(timestamp(start)), None, limit)
        .await
        .unwrap();

    let ids: Vec<_> = trades.iter().map(|t| t.trade_id.to_string()).collect();
    assert_eq!(ids, expected);
    assert_eq!(
        state.futures_executions_requests.load(Ordering::Relaxed),
        requests
    );
}

/// Returns a Spot trades response with one row per `(id, time)`.
fn spot_trades_page(rows: &[(u64, f64)], last: &str) -> String {
    let rows: Vec<_> = rows
        .iter()
        .map(|(id, time)| serde_json::json!(["105433.60000", "0.00027625", time, "b", "l", "", id]))
        .collect();
    serde_json::json!({"error": [], "result": {"XBTUSDT": rows, "last": last}}).to_string()
}

#[rstest]
#[case::spot(KrakenProductType::Spot, "BTC/USDT.KRAKEN", 999, "2")]
#[case::futures(
    KrakenProductType::Futures,
    "PF_ETHUSD.KRAKEN",
    1,
    "553b3f49-d671-4eb4-94c9-db1c447f8a74"
)]
#[tokio::test]
async fn test_request_trades_failed_refill_returns_partial_response(
    #[case] product: KrakenProductType,
    #[case] id: InstrumentId,
    #[case] count: usize,
    #[case] first: &str,
    #[values(false, true)] disconnect: bool,
) {
    let (addr, state) = start_test_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let config = create_data_config(addr, product);

    let mut client: Box<dyn DataClient> = match product {
        KrakenProductType::Spot => {
            Box::new(KrakenSpotDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap())
        }
        KrakenProductType::Futures => {
            Box::new(KrakenFuturesDataClient::new(*KRAKEN_CLIENT_ID, config).unwrap())
        }
    };

    let load_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            id,
            None,
            None,
            None,
            load_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    collect_data_events_until_response(&mut rx, load_id, Duration::from_secs(5)).await;

    let failure = state.trade_refill_failure.get_or_init(|| {
        if disconnect {
            TradeRefillFailure::Hanging(tokio::sync::Notify::new())
        } else {
            TradeRefillFailure::Forbidden
        }
    });

    let (start, end) = match product {
        KrakenProductType::Spot => {
            let start = 1_762_795_433_971_745_000;
            let mut rows = vec![(1, 1_762_795_433.971_744_5)];
            rows.extend((2..=1_000).map(|i| (i, 1_762_795_433.0 + i as f64)));
            state
                .spot_trades_pages
                .lock()
                .await
                .insert((start - 1_000).to_string(), spot_trades_page(&rows, "next"));
            (Some(timestamp(start)), None)
        }
        KrakenProductType::Futures => {
            *state.futures_executions_page.lock().await = Some(2);
            (Some(timestamp(1_764_206_268_219_000_001)), None)
        }
    };

    let request_id = UUID4::new();
    client
        .request_trades(RequestTrades::new(
            id,
            start,
            end,
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    if let TradeRefillFailure::Hanging(entered) = failure {
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        client.disconnect().await.unwrap();
    }

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected a failed refill")
    };

    let Some(DataResponse::Trades(response)) = failure.response else {
        panic!("missing partial trades")
    };

    assert_eq!(failure.request_id, request_id);

    let reason = if disconnect { "cancelled" } else { "403" };
    assert!(failure.reason.contains(reason), "{}", failure.reason);
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.single_instrument_id().unwrap(), id);
    assert_eq!(response.data.len(), count);
    assert_eq!(response.data[0].trade_id.as_str(), first);
    assert!(
        response
            .data
            .iter()
            .all(|trade| trade.ts_init == trade.ts_event)
    );
}

// A page of 1,000 trades from 10218208 to 10219207, and the page from its `last`, which repeats
// the boundary trade
#[rstest]
#[case::full(1_000, 1_762_795_433_971_745_000, None, None, 10_218_209..=10_219_208, 2)]
#[case::limit_of_a_page(1_000, 1_762_795_433_971_745_000, Some(1_000), None, 10_218_209..=10_219_208, 2)]
#[case::limit_within_the_page(1_000, 1_762_795_433_971_745_000, Some(2), None, 10_218_209..=10_218_210, 1)]
#[case::nothing_before_start(1_000, 1_762_795_433_971_744_500, None, None, 10_218_208..=10_219_207, 1)]
#[case::end_within_page(1_000, 1_762_795_433_971_745_000, None, Some(1_762_795_459_000_000_000), 10_218_209..=10_218_210, 1)]
#[case::page_not_full(999, 1_762_795_433_971_745_000, None, None, 10_218_209..=10_219_206, 1)]
#[tokio::test]
async fn test_spot_domain_request_trades_fills_a_page_cut_by_the_start(
    #[case] rows: u64,
    #[case] start: u64,
    #[case] limit: Option<u64>,
    #[case] end: Option<u64>,
    #[case] expected: std::ops::RangeInclusive<u64>,
    #[case] requests: usize,
) {
    let (addr, state) = start_test_server().await;
    let mut page = vec![(10_218_208, 1_762_795_433.971_744_5)];
    page.extend((1..rows).map(|i| (10_218_208 + i, 1_762_795_457.846_737_4 + (i - 1) as f64)));

    if rows == 1_000 {
        page[999].1 = 1_762_820_035.982_277_6;
    }

    let last = "1762820035982277754";

    let next = [
        (10_219_207, 1_762_820_035.982_277_6),
        (10_219_208, 1_762_820_040.5),
        (10_219_209, 1_762_820_041.5),
    ];

    state.spot_trades_pages.lock().await.extend([
        ((start - 1_000).to_string(), spot_trades_page(&page, last)),
        (last.to_string(), spot_trades_page(&next, last)),
    ]);
    let client = load_spot_client(addr).await;
    let instrument_id = InstrumentId::from("BTC/USDT.KRAKEN");

    let trades = client
        .request_trades(
            instrument_id,
            Some(timestamp(start)),
            end.map(timestamp),
            limit,
        )
        .await
        .unwrap();

    let ids: Vec<_> = trades.iter().map(|t| t.trade_id.to_string()).collect();
    let expected: Vec<_> = expected.map(|id| id.to_string()).collect();
    assert_eq!(ids, expected);
    assert!(trades.iter().all(|t| t.ts_init == t.ts_event));
    assert_eq!(state.trades_requests.load(Ordering::Relaxed), requests);
}

// The fixture's first two trades are 10218208 at 1762795433.9717445 and 10218209 at
// 1762795457.8467374
#[rstest]
#[case::start_at_a_trade(
    Some(1_762_795_433_971_744_500),
    None,
    Some(1),
    &[("10218208", 1_762_795_433_971_744_500)],
    Some("1762795433971743500")
)]
#[case::start_past_a_trade(
    Some(1_762_795_433_971_744_501),
    None,
    Some(1),
    &[("10218209", 1_762_795_457_846_737_400)],
    Some("1762795433971743501")
)]
#[case::end_at_a_trade(
    None,
    Some(1_762_795_433_971_744_500),
    None,
    &[("10218208", 1_762_795_433_971_744_500)],
    None
)]
#[case::end_before_a_trade(None, Some(1_762_795_433_971_744_499), None, &[], None)]
#[tokio::test]
async fn test_spot_domain_request_trades_keeps_venue_precision(
    #[case] start: Option<u64>,
    #[case] end: Option<u64>,
    #[case] limit: Option<u64>,
    #[case] expected: &[(&str, u64)],
    #[case] since: Option<&str>,
) {
    let (addr, state) = start_test_server().await;
    let client = load_spot_client(addr).await;
    let instrument_id = InstrumentId::from("BTC/USDT.KRAKEN");

    let trades: Vec<TradeTick> = client
        .request_trades(
            instrument_id,
            start.map(timestamp),
            end.map(timestamp),
            limit,
        )
        .await
        .unwrap();

    let rows = trim_trades_response(instrument_id, trades, start, end);
    let expected: Vec<_> = expected
        .iter()
        .map(|(id, ts)| (id.to_string(), *ts, *ts))
        .collect();

    let query = state.last_trades_query.lock().await.clone().unwrap();
    assert_eq!(rows, expected);
    assert_eq!(query.get("since").map(String::as_str), since);
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_instruments() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_instruments().await;
    assert!(
        result.is_ok(),
        "Failed to get futures instruments: {result:?}"
    );

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert!(!response.instruments.is_empty());
    assert_eq!(response.instruments[0].symbol, "PI_XBTUSD");
    assert_eq!(response.instruments[0].base, "BTC");
    assert_eq!(response.instruments[0].quote, "USD");
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_instrument_statuses() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let statuses = client.request_instrument_statuses().await.unwrap();

    assert_eq!(
        statuses.get(&InstrumentId::from("PI_XBTUSD.KRAKEN")),
        Some(&MarketStatusAction::Trading),
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_tickers() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_tickers().await;
    assert!(result.is_ok(), "Failed to get futures tickers: {result:?}");

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert!(!response.tickers.is_empty());

    let ticker = &response.tickers[0];
    assert_eq!(ticker.symbol, "PI_XBTUSD");
    assert_eq!(ticker.mark_price, Some(dec!(91506.6009839176)));
    assert_eq!(ticker.index_price, Some(dec!(91468.38)));
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_ohlc_trade() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client
        .get_ohlc("trade", "PI_XBTUSD", "1h", None, None)
        .await;
    assert!(
        result.is_ok(),
        "Failed to get futures trade candles: {result:?}"
    );

    let response = result.unwrap();
    assert!(!response.candles.is_empty());
    assert_eq!(response.candles.len(), 3);

    let candle = &response.candles[0];
    assert_eq!(candle.time, 1_731_715_200_000);
    assert_eq!(candle.open, "91069");
    assert_eq!(candle.close, "91045.5");
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_ohlc_mark() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_ohlc("mark", "PI_XBTUSD", "1h", None, None).await;
    assert!(
        result.is_ok(),
        "Failed to get futures mark candles: {result:?}"
    );

    let response = result.unwrap();
    assert!(!response.candles.is_empty());

    let candle = &response.candles[0];
    assert_eq!(candle.time, 1_731_715_200_000);
    assert!(candle.open.contains('.'));
    assert_eq!(candle.volume, "0");
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_ohlc_spot() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_ohlc("spot", "PI_XBTUSD", "1h", None, None).await;
    assert!(
        result.is_ok(),
        "Failed to get futures spot/index candles: {result:?}"
    );

    let response = result.unwrap();
    assert!(!response.candles.is_empty());

    let candle = &response.candles[0];
    assert_eq!(candle.time, 1_731_715_200_000);
    assert!(candle.open.contains('.'));
    assert_eq!(candle.volume, "0");
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_public_executions() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client
        .get_public_executions("PF_XBTUSD", None, None, None, None)
        .await;

    assert!(result.is_ok(), "Expected success, was: {:?}", result.err());
    let response = result.unwrap();
    assert!(
        !response.elements.is_empty(),
        "Expected at least one execution"
    );

    // Verify execution data
    let element = &response.elements[0];
    let execution = &element.event.execution.execution;
    assert!(!execution.uid.is_empty());
    assert!(!execution.price.is_empty());
    assert!(!execution.quantity.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_open_orders() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_open_orders(Some(true), None).await;
    assert!(result.is_ok(), "Failed to get open orders: {result:?}");

    let orders = result.unwrap();
    assert_eq!(orders.len(), 2);
    assert!(orders.contains_key("O26VBY-ISGAE-JP5TLU"));
    assert!(orders.contains_key("OYEQF4-FDE4C-NMUYUI"));

    let first_order = orders.get("O26VBY-ISGAE-JP5TLU").unwrap();
    assert_eq!(first_order.status, KrakenOrderStatus::Open);
    assert_eq!(first_order.descr.pair, "XBTUSDT");
    assert_eq!(first_order.vol, "0.50000000");
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_closed_orders() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client
        .get_closed_orders(Some(true), None, None, None, None, None)
        .await;
    assert!(result.is_ok(), "Failed to get closed orders: {result:?}");

    let orders = result.unwrap();
    assert_eq!(orders.len(), 2);
    assert!(orders.contains_key("O5KZFT-GH3AD-LP6TLU"));
    assert!(orders.contains_key("OCLOSED-2-TESTID"));

    let first_order = orders.get("O5KZFT-GH3AD-LP6TLU").unwrap();
    assert_eq!(first_order.status, KrakenOrderStatus::Closed);
    assert_eq!(first_order.vol_exec, "0.50000000");
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_trades_history() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client
        .get_trades_history(None, Some(true), None, None, None)
        .await;
    assert!(result.is_ok(), "Failed to get trades history: {result:?}");

    let trades = result.unwrap();
    assert!(!trades.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_open_orders() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_open_orders().await;
    assert!(
        result.is_ok(),
        "Failed to get futures open orders: {result:?}"
    );

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert_eq!(response.open_orders.len(), 3);

    let first_order = &response.open_orders[0];
    assert_eq!(first_order.order_id, "2ce038ae-c144-4de7-a0f1-82f7f4fca864");
    assert_eq!(first_order.symbol, "PI_ETHUSD");
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_order_status_reports_uses_position_size_for_attached_trigger()
{
    let (addr, _) = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = KrakenFuturesHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    // The fixture also lists a `PI_ETHUSD` order; holding that contract keeps the read unscoped,
    // which is the read mass status performs.
    client.cache_instrument(create_test_inverse_futures_instrument());

    let account_id = AccountId::from("KRAKEN-001");
    let reports = client
        .request_order_status_reports(account_id, None, None, None, true)
        .await
        .unwrap();

    assert_eq!(reports.len(), 3);
    assert_eq!(
        reports
            .iter()
            .map(|report| report.venue_order_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "2ce038ae-c144-4de7-a0f1-82f7f4fca864",
            "c8135f52-2a86-4e26-b629-43cc37da9dbf",
            "7a9f8b3e-1c2d-4e5f-9a8b-7c6d5e4f3a2b",
        ]
    );
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("PI_ETHUSD.KRAKEN")
    );

    let report = reports
        .iter()
        .find(|report| report.venue_order_id.as_str() == "c8135f52-2a86-4e26-b629-43cc37da9dbf")
        .unwrap();
    assert_eq!(report.account_id, account_id);
    assert_eq!(report.instrument_id, InstrumentId::from("PI_XBTUSD.KRAKEN"));
    assert_eq!(report.client_order_id, None);
    assert_eq!(report.order_side, Some(ModelOrderSide::Buy));
    assert_eq!(report.order_type, ModelOrderType::MarketIfTouched);
    assert_eq!(report.time_in_force, TimeInForce::Gtc);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.quantity, Quantity::from("8000"));
    assert_eq!(report.filled_qty, Quantity::from("0"));
    assert_eq!(report.price, None);
    assert_eq!(report.trigger_price, Some(Price::from("1880.4")));
    assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
    assert!(report.reduce_only);
}

/// Unscoped, the same read fails on the `PI_ETHUSD` row the fixture instruments do not hold: an
/// in-scope open order that cannot be resolved is an error, not a skipped row.
#[rstest]
#[tokio::test]
async fn test_futures_raw_order_status_reports_fail_on_an_unresolved_open_order() {
    let (addr, _state) = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = KrakenFuturesHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    let error = client
        .request_order_status_reports(AccountId::from("KRAKEN-001"), None, None, None, true)
        .await
        .expect_err("an unresolvable in-scope open order must fail the read");

    assert!(
        error
            .to_string()
            .contains("OpenOrders: instrument not in cache for futures symbol PI_ETHUSD"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_submit_order_uses_submitted_size_for_attached_trigger() {
    let (addr, _) = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = KrakenFuturesHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    let account_id = AccountId::from("KRAKEN-001");
    let report = client
        .submit_order(
            account_id,
            InstrumentId::from("PI_XBTUSD.KRAKEN"),
            ClientOrderId::from("test-order-001"),
            ModelOrderSide::Buy,
            ModelOrderType::MarketIfTouched,
            Quantity::from("1234"),
            TimeInForce::Gtc,
            None,
            Some(Price::from("1880.4")),
            Some(TriggerType::LastPrice),
            true,
            false,
        )
        .await
        .unwrap();

    assert_eq!(report.account_id, account_id);
    assert_eq!(report.instrument_id, InstrumentId::from("PI_XBTUSD.KRAKEN"));
    assert_eq!(
        report.venue_order_id,
        VenueOrderId::from("c8135f52-2a86-4e26-b629-43cc37da9dbf")
    );
    assert_eq!(report.order_side, Some(ModelOrderSide::Buy));
    assert_eq!(report.order_type, ModelOrderType::MarketIfTouched);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.quantity, Quantity::from("1234"));
    assert_eq!(report.filled_qty, Quantity::from("0"));
    assert_eq!(report.price, None);
    assert_eq!(report.trigger_price, Some(Price::from("1880.4")));
    assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
    assert!(report.reduce_only);
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_order_events() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_order_events(None, None, None).await;
    assert!(
        result.is_ok(),
        "Failed to get futures order events: {result:?}"
    );

    let response = result.unwrap();
    assert_eq!(response.order_events.len(), 3);

    let first_event = &response.order_events[0].order;
    assert_eq!(first_event.order_id, "c8a35168-8d52-4609-944f-3f32bb0d5c77");
    assert_eq!(first_event.symbol, "PI_XBTUSD");
    assert_eq!(first_event.filled, dec!(5000));
    assert_eq!(first_event.quantity, dec!(5000));

    let third_event = &response.order_events[2].order;
    assert_eq!(third_event.symbol, "pi_xbtusd");
    assert_eq!(third_event.filled, dec!(0));
    assert!(third_event.reduce_only);
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_fills() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_fills(None).await;
    assert!(result.is_ok(), "Failed to get futures fills: {result:?}");

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert_eq!(response.fills.len(), 3);

    let first_fill = &response.fills[0];
    assert_eq!(first_fill.fill_id, "cad76f07-814e-4dc6-8478-7867407b6bff");
    assert_eq!(first_fill.symbol, "PI_XBTUSD");
    assert_eq!(first_fill.size, dec!(5000));
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_get_open_positions() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_open_positions().await;
    assert!(
        result.is_ok(),
        "Failed to get futures open positions: {result:?}"
    );

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert_eq!(response.open_positions.len(), 2);

    let first_position = &response.open_positions[0];
    assert_eq!(first_position.symbol, "PI_XBTUSD");
    assert_eq!(first_position.size, dec!(8000));
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_add_order() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let params = KrakenSpotAddOrderParamsBuilder::default()
        .pair("XBTUSD")
        .side(KrakenOrderSide::Buy)
        .order_type(KrakenOrderType::Limit)
        .volume("0.01")
        .price("50000")
        .build()
        .unwrap();

    let result = client.add_order(&params).await;
    assert!(result.is_ok(), "Failed to add order: {result:?}");

    let response = result.unwrap();
    assert_eq!(response.txid.len(), 1);
    assert_eq!(response.txid[0], "OUF4EM-FRGI2-MQMWZD");
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_cancel_order() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let params = KrakenSpotCancelOrderParamsBuilder::default()
        .txid("OUF4EM-FRGI2-MQMWZD")
        .build()
        .unwrap();

    let result = client.cancel_order(&params).await;
    assert!(result.is_ok(), "Failed to cancel order: {result:?}");

    let response = result.unwrap();
    assert_eq!(response.count, 1);
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_send_order() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let mut params = HashMap::new();
    params.insert("symbol".to_string(), "PI_XBTUSD".to_string());
    params.insert("side".to_string(), "buy".to_string());
    params.insert("orderType".to_string(), "lmt".to_string());
    params.insert("size".to_string(), "1".to_string());
    params.insert("limitPrice".to_string(), "50000".to_string());

    let result = client.send_order(params).await;
    assert!(result.is_ok(), "Failed to send order: {result:?}");

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert_eq!(response.send_status.unwrap().status, "placed");
}

#[rstest]
#[tokio::test]
async fn test_futures_raw_cancel_order() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client
        .cancel_order(
            Some("c8a35168-8d52-4609-944f-3f32bb0d5c77".to_string()),
            None,
        )
        .await;
    assert!(result.is_ok(), "Failed to cancel order: {result:?}");

    let response = result.unwrap();
    assert_eq!(response.result, KrakenApiResult::Success);
    assert_eq!(response.cancel_status.status, KrakenSendStatus::Cancelled);
}

/// The base URL of a venue answering every request with `body`.
async fn serve_response(body: &str) -> String {
    let body = body.to_string();
    let app = Router::new().fallback(move || {
        let body = body.clone();
        async move { ([(header::CONTENT_TYPE, "application/json")], body) }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("http://{addr}")
}

/// A futures client, with the test instrument cached, of a venue answering every request with
/// `body`.
async fn futures_client_answered_with(body: &str) -> KrakenFuturesHttpClient {
    let client = KrakenFuturesHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(serve_response(body).await),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    client.cache_instrument(create_test_futures_instrument());
    client
}

/// A raw futures client of a venue answering every request with `body`.
async fn futures_raw_client_answered_with(body: &str) -> KrakenFuturesRawHttpClient {
    KrakenFuturesRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(serve_response(body).await),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap()
}

/// Every order endpoint whose response model requires a status reports the codes of Kraken's error
/// body.
#[rstest]
#[case::one_code(
    r#"{"result":"error","error":"apiLimitExceeded","serverTime":"2026-12-27T00:00:00.000Z"}"#,
    &["apiLimitExceeded"]
)]
#[case::repeated_code(
    r#"{"result":"error","error":"apiLimitExceeded","errors":["apiLimitExceeded"]}"#,
    &["apiLimitExceeded"]
)]
#[case::more_codes(
    r#"{"result":"error","error":"apiLimitExceeded","errors":["Server Error"]}"#,
    &["apiLimitExceeded", "Server Error"]
)]
#[tokio::test]
async fn test_futures_raw_order_endpoints_report_error_codes(
    #[case] body: &str,
    #[case] expected: &[&str],
) {
    let client = futures_raw_client_answered_with(body).await;

    let errors = [
        client.submit_orders_batch(vec![]).await.unwrap_err(),
        client.edit_orders_batch(vec![]).await.unwrap_err(),
        client
            .cancel_order(Some("V-1".to_string()), None)
            .await
            .unwrap_err(),
        client.cancel_all_orders(None).await.unwrap_err(),
    ];

    for error in errors {
        let KrakenHttpError::ApiError(codes) = error else {
            panic!("expected an API error, was {error:?}");
        };

        assert_eq!(codes, expected);
    }
}

/// A body that is not Kraken's error body alone stays unparsed, since it may report on an order.
#[rstest]
#[case::empty_code(r#"{"result":"error","error":""}"#)]
#[case::no_code(r#"{"result":"error","errors":["authenticationError"]}"#)]
#[case::code_under_success(r#"{"result":"success","error":"authenticationError"}"#)]
#[case::code_beside_an_unreadable_item(
    r#"{"result":"error","error":"authenticationError","batchStatus":[{"order_tag":"0"}]}"#
)]
#[tokio::test]
async fn test_futures_raw_batch_leaves_another_body_unparsed(#[case] body: &str) {
    let client = futures_raw_client_answered_with(body).await;

    let error = client.submit_orders_batch(vec![]).await.unwrap_err();

    assert!(matches!(error, KrakenHttpError::ParseError(_)), "{error:?}");
}

/// Items beside an error code are returned for each to settle its own order.
#[rstest]
#[tokio::test]
async fn test_futures_raw_batch_returns_the_items_beside_an_error_code() {
    let client = futures_raw_client_answered_with(
        r#"{"result":"error","error":"authenticationError","batchStatus":[{"order_tag":"0","status":"placed","order_id":"F-1"}]}"#,
    )
    .await;

    let response = client.submit_orders_batch(vec![]).await.unwrap();

    assert_eq!(response.result, KrakenApiResult::Error);
    assert_eq!(response.batch_status.len(), 1);
    assert_eq!(response.batch_status[0].status, "placed");
}

/// A cancel succeeds only when Kraken reports success and says it canceled the order.
#[rstest]
#[case::canceled("success", "cancelled", true)]
#[case::filled("success", "filled", false)]
#[case::not_found("success", "notFound", false)]
#[case::error_result("error", "cancelled", false)]
#[tokio::test]
async fn test_futures_domain_cancel_order_requires_a_cancelled_status(
    #[case] result: &str,
    #[case] status: &str,
    #[case] canceled: bool,
) {
    let body = format!(
        r#"{{"result":"{result}","cancelStatus":{{"status":"{status}","order_id":"V-1"}}}}"#
    );
    let client = futures_client_answered_with(&body).await;

    let result = client
        .cancel_order(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("PF_XBTUSD.KRAKEN"),
            None,
            Some(VenueOrderId::from("V-1")),
        )
        .await;

    let expected = if canceled {
        Ok(())
    } else {
        Err(format!("Order cancellation failed: {status}"))
    };

    assert_eq!(result.map_err(|e| e.to_string()), expected);
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_cancel_orders_batch_counts_beside_a_filled_order() {
    let client = futures_client_answered_with(
        r#"{"result":"success","batchStatus":[{"order_id":"V-1","status":"cancelled"},{"order_id":"V-2","status":"filled"}]}"#,
    )
    .await;

    let count = client
        .cancel_orders_batch(vec![VenueOrderId::from("V-1"), VenueOrderId::from("V-2")])
        .await
        .unwrap();

    assert_eq!(count, 1);
}

/// The statuses the batch methods return carry the code of Kraken's error body.
#[rstest]
#[tokio::test]
async fn test_futures_domain_batches_report_the_error_code() {
    let client =
        futures_client_answered_with(r#"{"result":"error","error":"apiLimitExceeded"}"#).await;
    let instrument_id = InstrumentId::from("PF_XBTUSD.KRAKEN");

    let submitted = client
        .submit_orders_batch(vec![(
            instrument_id,
            ClientOrderId::new("batch-error-1"),
            ModelOrderSide::Buy,
            ModelOrderType::Limit,
            Quantity::from("1"),
            TimeInForce::Gtc,
            Some(Price::from("45000")),
            None,
            None,
            false,
            false,
        )])
        .await
        .unwrap();
    let edited = client
        .edit_orders_batch(vec![(
            instrument_id,
            None,
            Some(VenueOrderId::from("V-1")),
            Some(Quantity::from("1")),
            None,
            None,
        )])
        .await
        .unwrap();

    let submitted: Vec<_> = submitted.into_iter().map(|status| status.status).collect();
    assert_eq!(submitted, ["batch_error: API error: apiLimitExceeded"]);
    assert_eq!(edited, ["batch_error: API error: apiLimitExceeded"]);
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_rate_limit_error() {
    let state = Arc::new(TestServerState::default());
    state.rate_limit_after.store(3, Ordering::SeqCst);

    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    // API secret must be base64-encoded
    let api_secret = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "secret");
    let client = KrakenSpotRawHttpClient::with_credentials(
        "test_key".to_string(),
        api_secret,
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let mut last_error = None;

    for _ in 0..10 {
        match client.get_open_orders(None, None).await {
            Ok(_) => {}
            Err(e) => {
                last_error = Some(e);
                break;
            }
        }
    }

    assert!(last_error.is_some(), "Expected rate limit error");
    let error = last_error.unwrap();
    assert!(
        error.to_string().contains("Rate limit")
            || error.to_string().contains("429")
            || error.to_string().contains("TOO_MANY"),
        "Expected rate limit error message, was: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_api_error_response() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_websockets_token().await;
    assert!(result.is_err());

    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("credentials") || error.to_string().contains("Missing"),
        "Expected credentials error, was: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_trades_missing_cached_instrument_returns_parse_error() {
    let client =
        KrakenFuturesHttpClient::new(KrakenEnvironment::Live, None, 10, None, None, None, None, 5)
            .unwrap();

    let instrument_id = InstrumentId::from("UNKNOWN.KRAKEN");
    let result = client.request_trades(instrument_id, None, None, None).await;
    match result {
        Err(KrakenHttpError::ParseError(message)) => {
            assert_eq!(message, format!("{INSTRUMENT_NOT_FOUND}: {instrument_id}"));
        }
        other => panic!("Expected parse error, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_trades() {
    let (addr, state) = start_test_server().await;
    let client = load_futures_client(addr).await;
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");

    // Count-only requests fetch the most recent page with `sort=desc`
    let end = Timestamp::from_millisecond(1_764_206_270_368).unwrap();
    let trades = client
        .request_trades(instrument_id, None, Some(end), None)
        .await
        .expect("Failed to request futures trades");

    {
        let query = state.last_executions_query.lock().await;
        let sort = query.as_ref().and_then(|params| params.get("sort"));
        assert_eq!(sort.map(String::as_str), Some("desc"));
    }

    // The `sort=desc` page is reversed back to ascending chronological order
    assert!(
        trades.len() >= 2,
        "need >=2 parsed trades to assert ordering, was {}",
        trades.len()
    );
    assert!(
        trades.windows(2).all(|w| w[0].ts_event <= w[1].ts_event),
        "count-only futures trades must be ascending by ts_event"
    );
    assert!(trades.iter().all(|t| t.ts_init == t.ts_event));
    assert!(trades[trades.len() - 1].ts_init <= UnixNanos::from(1_764_206_270_368_000_000));

    // A count-only limit keeps the most recent trade (tail after reversal)
    let limited = client
        .request_trades(instrument_id, None, None, Some(1))
        .await
        .expect("Failed to request limited futures trades");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].trade_id, trades[trades.len() - 1].trade_id);

    // Anchored requests page forward from `start` with `sort=asc`
    let start = Some(Timestamp::from_second(1_700_000_000).unwrap());
    let result = client
        .request_trades(instrument_id, start, None, None)
        .await;
    assert!(
        result.is_ok(),
        "Failed to request anchored futures trades: {result:?}"
    );

    {
        let query = state.last_executions_query.lock().await;
        let sort = query.as_ref().and_then(|params| params.get("sort"));
        assert_eq!(sort.map(String::as_str), Some("asc"));
    }
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_instruments_includes_tokenized_contract() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();

    let tokenized_future = instruments
        .iter()
        .find(|instrument| instrument.raw_symbol().as_str() == "PF_AAPLxUSD")
        .expect("Expected tokenized futures instrument");

    match tokenized_future {
        InstrumentAny::CryptoPerpetual(perp) => {
            assert_eq!(perp.id.symbol.as_str(), "PF_AAPLxUSD");
            assert_eq!(perp.base_currency.code, "AAPLx");
            assert_eq!(perp.quote_currency.code, "USD");
            assert_eq!(perp.size_increment.as_decimal(), dec!(0.01));
        }
        _ => panic!("Expected CryptoPerpetual"),
    }
}

#[cfg(feature = "high-precision")]
#[rstest]
#[tokio::test]
async fn test_futures_domain_request_instruments_includes_precision_10_contract() {
    let (addr, _) = start_test_server().await;
    let client = KrakenFuturesHttpClient::new(
        KrakenEnvironment::Live,
        Some(format!("http://{addr}")),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();
    let instrument = instruments
        .iter()
        .find(|instrument| instrument.raw_symbol().as_str() == "PF_PEPEUSD")
        .expect("PF_PEPEUSD instrument");

    assert_eq!(instrument.price_precision(), 10);
    assert_eq!(instrument.price_increment(), Price::from("0.0000000001"));
}

#[cfg(not(feature = "high-precision"))]
#[rstest]
#[tokio::test]
async fn test_futures_domain_request_instruments_rejects_partial_catalog() {
    let (addr, state) = start_test_server().await;
    state
        .futures_instruments_over_precision
        .store(true, Ordering::Relaxed);
    let client = KrakenFuturesHttpClient::new(
        KrakenEnvironment::Live,
        Some(format!("http://{addr}")),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let error = client.request_instruments().await.unwrap_err();
    match error {
        KrakenHttpError::ParseError(message) => assert_eq!(
            message,
            "Cannot parse Kraken Futures instrument 'PF_PEPEUSD': tick_size 0.0000000001 requires \
             precision 10, but this build supports at most 9; enable the 'high-precision' Cargo \
             feature and rebuild"
        ),
        other => panic!("Expected parse error, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_bars() {
    let (addr, _state) = start_test_server().await;
    let client = load_futures_client(addr).await;
    let bar_type = BarType::from("PI_XBTUSD.KRAKEN-1-HOUR-LAST-INTERNAL");

    let end = Timestamp::from_second(1_731_722_400).unwrap();
    let result = client.request_bars(bar_type, None, Some(end), None).await;
    assert!(result.is_ok(), "Failed to request futures bars: {result:?}");

    let bars = result.unwrap();
    let times: Vec<_> = bars
        .iter()
        .map(|b| (b.ts_event.as_u64(), b.ts_init.as_u64()))
        .collect();
    let expected = bar_rows(&[1_731_715_200, 1_731_718_800], 3_600);
    assert_eq!(times, expected);
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_request_book_snapshot() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments(None).await.unwrap();
    client.cache_instruments(&instruments);

    let instrument_id = InstrumentId::from("BTC/USDT.KRAKEN");
    let result = client.request_book_snapshot(instrument_id, Some(5)).await;
    assert!(
        result.is_ok(),
        "Failed to request book snapshot: {result:?}"
    );

    let book = result.unwrap();
    assert!(book.best_bid_price().is_some());
    assert!(book.best_ask_price().is_some());
    // HTTP snapshot must not advance the book's high-water sequence; the WS
    // subscription owns sequencing once it starts streaming deltas.
    assert_eq!(book.sequence, 0);
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_book_snapshot() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesHttpClient::new(
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");
    let result = client.request_book_snapshot(instrument_id, None).await;
    assert!(
        result.is_ok(),
        "Failed to request futures book snapshot: {result:?}"
    );

    let book = result.unwrap();
    assert_eq!(book.best_bid_price(), Some(Price::from("105900.0")));
    assert_eq!(book.best_ask_price(), Some(Price::from("105950.0")));
    // HTTP snapshot must not advance the book's high-water sequence; the WS
    // subscription owns sequencing once it starts streaming deltas.
    assert_eq!(book.sequence, 0);
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_request_funding_rates() {
    let (addr, _state) = start_test_server().await;
    let client = load_futures_client(addr).await;
    let instrument_id = InstrumentId::from("PF_ETHUSD.KRAKEN");
    let end = Timestamp::from_second(1_752_220_800).unwrap();
    let result = client
        .request_funding_rates(instrument_id, None, Some(end), None)
        .await;
    assert!(
        result.is_ok(),
        "Failed to request funding rates: {result:?}"
    );

    let rates = result.unwrap();
    assert_eq!(rates.len(), 3);
    assert_eq!(rates[0].instrument_id, instrument_id);
    assert_eq!(rates[0].rate, dec!(0.00015));

    // Rates are returned in ascending chronological order (oldest first)
    assert!(rates[0].ts_event < rates[1].ts_event);
    assert!(rates[1].ts_event < rates[2].ts_event);
    assert!(rates.iter().all(|r| r.ts_init == r.ts_event));
    assert_eq!(rates[2].ts_init, UnixNanos::from(1_752_220_800_000_000_000));
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_submit_orders_batch_preserves_status_order() {
    use nautilus_model::enums::AccountType;

    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instrument_id = InstrumentId::from("XBT/USD.KRAKEN");
    client.cache_instrument(InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new("XBTUSD"))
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
    ));

    let statuses = client
        .submit_orders_batch(
            vec![
                (
                    InstrumentId::from("ETH/USD.KRAKEN"),
                    ClientOrderId::new("missing-cache"),
                    ModelOrderSide::Buy,
                    ModelOrderType::Limit,
                    Quantity::from("0.01"),
                    TimeInForce::Gtc,
                    None,
                    Some(Price::from("50000")),
                    None,
                    None,
                    None,
                    None,
                    false,
                    false,
                    false,
                    None,
                    None,
                ),
                (
                    instrument_id,
                    ClientOrderId::new("batch-ok-1"),
                    ModelOrderSide::Buy,
                    ModelOrderType::Limit,
                    Quantity::from("0.02"),
                    TimeInForce::Gtc,
                    None,
                    Some(Price::from("50010")),
                    None,
                    None,
                    None,
                    None,
                    false,
                    false,
                    false,
                    None,
                    None,
                ),
                (
                    instrument_id,
                    ClientOrderId::new("batch-ok-2"),
                    ModelOrderSide::Sell,
                    ModelOrderType::Limit,
                    Quantity::from("0.03"),
                    TimeInForce::Gtc,
                    None,
                    Some(Price::from("50020")),
                    None,
                    None,
                    None,
                    None,
                    false,
                    true,
                    false,
                    None,
                    None,
                ),
            ],
            AccountType::Cash,
        )
        .await
        .unwrap();

    assert_eq!(statuses.len(), 3);
    assert!(statuses[0].starts_with("validation_error:"));
    assert_eq!(statuses[1], "placed");
    assert_eq!(statuses[2], "EOrder:Post only order");
}

#[rstest]
#[tokio::test]
async fn test_spot_domain_submit_orders_batch_singleton_falls_back_to_add_order() {
    use nautilus_model::enums::AccountType;

    let state = Arc::new(TestServerState::default());
    let app = create_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instrument_id = InstrumentId::from("XBT/USD.KRAKEN");
    client.cache_instrument(InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new("XBTUSD"))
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
    ));

    let statuses = client
        .submit_orders_batch(
            vec![(
                instrument_id,
                ClientOrderId::new("batch-singleton"),
                ModelOrderSide::Buy,
                ModelOrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
            )],
            AccountType::Cash,
        )
        .await
        .unwrap();

    assert_eq!(statuses, vec!["placed".to_string()]);
    assert_eq!(state.add_order_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.add_order_batch_calls.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_futures_domain_edit_orders_batch_preserves_status_order() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenFuturesHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instrument = create_test_futures_instrument();
    client.cache_instrument(instrument);

    let instrument_id = InstrumentId::from("PF_XBTUSD.KRAKEN");
    let statuses = client
        .edit_orders_batch(vec![
            (
                instrument_id,
                None,
                None,
                Some(Quantity::from("10")),
                Some(Price::from("45000")),
                None,
            ),
            (
                instrument_id,
                Some(ClientOrderId::new("edit-order-1")),
                None,
                Some(Quantity::from("20")),
                Some(Price::from("45100")),
                None,
            ),
            (
                instrument_id,
                None,
                Some(VenueOrderId::new("venue-order-2")),
                None,
                Some(Price::from("45200")),
                Some(Price::from("44900")),
            ),
        ])
        .await
        .unwrap();

    assert_eq!(statuses.len(), 3);
    assert!(statuses[0].starts_with("validation_error:"));
    assert_eq!(statuses[1], "edited");
    assert_eq!(statuses[2], "insufficientAvailableFunds");
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_trade_balance() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client.get_trade_balance(None).await;
    assert!(result.is_ok(), "Failed to get trade balance: {result:?}");

    let tb = result.unwrap();
    assert_eq!(tb.eb, "198750.42");
    assert_eq!(tb.m, "12500.00");
    assert_eq!(tb.mf, "185999.67");
    assert!(tb.ml.is_some());
}

#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_margin_does_not_lock_free_margin() {
    // Kraken TradeBalance exposes a single used-margin value `m` and free margin `mf`,
    // with no separate maintenance figure. Nautilus `MarginAccount::recalculate_balance`
    // sums `initial + maintenance` to compute locked, so duplicating `m` would double-lock
    // equity and diverge from Kraken's `mf = e - m`. Map `m` to `initial` and zero
    // `maintenance` so locked equals `m`.
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let state = client
        .request_account_state(account_id, AccountType::Margin, None)
        .await
        .unwrap();

    assert_eq!(state.account_type, AccountType::Margin);
    assert_eq!(state.margins.len(), 1, "expected one MarginBalance entry");
    let mb = &state.margins[0];
    assert_eq!(mb.initial.as_decimal(), dec!(12500));
    assert_eq!(
        mb.maintenance.as_decimal(),
        Decimal::ZERO,
        "maintenance must stay zero to avoid double-locking TradeBalance `m`"
    );
    assert_eq!(mb.currency.code, "USD");
}

#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_margin_with_gbp_asset_tags_currency() {
    let server_state = Arc::new(TestServerState::default());
    let app = create_router(server_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let state = client
        .request_account_state(account_id, AccountType::Margin, Some("ZGBP"))
        .await
        .unwrap();

    assert_eq!(state.margins.len(), 1);
    assert_eq!(
        state.margins[0].currency.code, "GBP",
        "MarginBalance currency should normalize ZGBP -> GBP"
    );

    let body = server_state
        .last_trade_balance_body
        .lock()
        .await
        .clone()
        .expect("TradeBalance handler must capture request body");
    assert!(
        body.contains("asset=ZGBP"),
        "request body should propagate asset=ZGBP, received: {body}"
    );

    if let Some(usd) = state.balances.iter().find(|b| b.currency.code == "USD") {
        assert_eq!(
            usd.locked.as_decimal().normalize(),
            dec!(1500),
            "USD wallet should carry only its own BalanceEx hold, not the GBP margin lock"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_margin_locked_from_free_margin() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let state = client
        .request_account_state(account_id, AccountType::Margin, None)
        .await
        .unwrap();

    let usd = state
        .balances
        .iter()
        .find(|b| b.currency.code == "USD")
        .expect("expected USD balance (equity-based synthetic entry)");
    assert_eq!(usd.total.as_decimal().normalize(), dec!(198499.67));
    assert_eq!(usd.free.as_decimal().normalize(), dec!(185999.67));
    assert_eq!(usd.locked.as_decimal().normalize(), dec!(12500));
}

#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_margin_other_wallets_lock_own_holds() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let state = client
        .request_account_state(account_id, AccountType::Margin, None)
        .await
        .unwrap();

    // Fixture holds from test_data/http_spot_balance_ex.json.
    for (code, expected_locked) in [("BTC", dec!(0.1)), ("ETH", dec!(0))] {
        let balance = state
            .balances
            .iter()
            .find(|b| b.currency.code == code)
            .unwrap_or_else(|| panic!("expected {code} wallet balance"));

        assert_eq!(
            balance.locked.as_decimal().normalize(),
            expected_locked.normalize(),
            "non-margin-asset wallet {code} must lock only its own BalanceEx hold, \
             never the TradeBalance used margin"
        );
        assert_eq!(
            balance.free.as_decimal(),
            balance.total.as_decimal() - balance.locked.as_decimal(),
            "free must derive from total minus the venue hold for {code}"
        );
    }
}

/// Cash balances must report the venue-held portion of each wallet.
///
/// Wallet balances are sourced from `BalanceEx`, whose per-asset `hold_trade` gives the amount
/// Kraken has reserved against resting orders. Sourcing them from `Balance` (totals only) forces
/// `locked = 0`, so `free` would report reserved funds as available.
#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_cash_locks_held_amounts() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let state = client
        .request_account_state(account_id, AccountType::Cash, None)
        .await
        .unwrap();

    // Fixture values from test_data/http_spot_balance_ex.json.
    let usd = state
        .balances
        .iter()
        .find(|b| b.currency.code == "USD")
        .expect("expected USD balance");
    assert_eq!(usd.total.as_decimal().normalize(), dec!(200000));
    assert_eq!(usd.locked.as_decimal().normalize(), dec!(1500));
    assert_eq!(usd.free.as_decimal().normalize(), dec!(198500));

    let xbt = state
        .balances
        .iter()
        .find(|b| b.currency.code == "BTC")
        .expect("expected XBT balance");
    assert_eq!(xbt.total.as_decimal().normalize(), dec!(0.5));
    assert_eq!(xbt.locked.as_decimal().normalize(), dec!(0.1));
    assert_eq!(xbt.free.as_decimal().normalize(), dec!(0.4));

    // A wallet with nothing held still reports the full balance as free.
    let eth = state
        .balances
        .iter()
        .find(|b| b.currency.code == "ETH")
        .expect("expected ETH balance");
    assert_eq!(eth.locked.as_decimal(), Decimal::ZERO);
    assert_eq!(eth.free, eth.total);
}

/// Credit-line accounts must include net credit in the available balance.
///
/// Kraken documents available funds as `balance + credit - credit_used - hold_trade`, so net
/// credit belongs in `total` for `free` to derive to that figure. `credit` and `credit_used` are
/// returned only for accounts holding a credit line, and are absent otherwise.
#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_cash_includes_net_credit() {
    let server_state = Arc::new(TestServerState::default());
    let app = create_router(server_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    *server_state.balance_ex_json.lock().await = Some(
        r#"{"error":[],"result":{
            "ZUSD":{"balance":"1000.00","hold_trade":"250.00","credit":"5000.00","credit_used":"2000.00"},
            "XXBT":{"balance":"0.0","hold_trade":"0.0","credit":"1.5","credit_used":"0.5"},
            "ETH":{"balance":"3.0","hold_trade":"1.0"}
        }}"#
        .to_string(),
    );

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let state = client
        .request_account_state(account_id, AccountType::Cash, None)
        .await
        .unwrap();

    // Net credit of 5000 - 2000 raises total above the 1000 wallet balance, and free becomes
    // 1000 + 5000 - 2000 - 250.
    let usd = state
        .balances
        .iter()
        .find(|b| b.currency.code == "USD")
        .expect("expected USD balance");
    assert_eq!(usd.total.as_decimal().normalize(), dec!(4000));
    assert_eq!(usd.locked.as_decimal().normalize(), dec!(250));
    assert_eq!(usd.free.as_decimal().normalize(), dec!(3750));

    // Available credit alone must keep the wallet, even with a zero balance.
    let xbt = state
        .balances
        .iter()
        .find(|b| b.currency.code == "BTC")
        .expect("expected XBT balance from available credit alone");
    assert_eq!(xbt.total.as_decimal().normalize(), dec!(1));
    assert_eq!(xbt.locked.as_decimal(), Decimal::ZERO);
    assert_eq!(xbt.free.as_decimal().normalize(), dec!(1));

    // Absent credit fields mean no credit line, so total stays the wallet balance.
    let eth = state
        .balances
        .iter()
        .find(|b| b.currency.code == "ETH")
        .expect("expected ETH balance");
    assert_eq!(eth.total.as_decimal().normalize(), dec!(3));
    assert_eq!(eth.locked.as_decimal().normalize(), dec!(1));
    assert_eq!(eth.free.as_decimal().normalize(), dec!(2));
}

/// A wallet Kraken lists at zero reaches the engine as a zero balance.
///
/// `BaseAccount::update_balances` only inserts, so a currency omitted from the snapshot keeps its
/// previous value; the zero is what clears it.
#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_reports_zero_wallets() {
    let server_state = Arc::new(TestServerState::default());
    let app = create_router(server_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    *server_state.balance_ex_json.lock().await = Some(
        r#"{"error":[],"result":{
            "ZUSD":{"balance":"1000.00","hold_trade":"0.0"},
            "XETH":{"balance":"0.0000000000","hold_trade":"0.0000000000"}
        }}"#
        .to_string(),
    );

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let state = client
        .request_account_state(AccountId::new("KRAKEN-001"), AccountType::Cash, None)
        .await
        .unwrap();

    let eth = state
        .balances
        .iter()
        .find(|b| b.currency.code == "ETH")
        .expect("a wallet listed at zero must still be reported");
    assert_eq!(eth.total.as_decimal(), Decimal::ZERO);
    assert_eq!(eth.locked.as_decimal(), Decimal::ZERO);
    assert_eq!(eth.free.as_decimal(), Decimal::ZERO);
}

#[rstest]
#[tokio::test]
async fn test_spot_request_margin_metrics_returns_full_snapshot() {
    let server_state = Arc::new(TestServerState::default());
    let app = create_router(server_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let metrics = client.request_margin_metrics(None).await.unwrap();

    // Fixture values from test_data/http_spot_trade_balance.json.
    assert_eq!(metrics.get("equity").map(String::as_str), Some("198499.67"));
    assert_eq!(
        metrics.get("free_margin").map(String::as_str),
        Some("185999.67")
    );
    assert_eq!(
        metrics.get("used_margin").map(String::as_str),
        Some("12500.00")
    );
    assert_eq!(
        metrics.get("unrealized_pnl").map(String::as_str),
        Some("-250.75")
    );
    assert_eq!(
        metrics.get("margin_level").map(String::as_str),
        Some("1587.99")
    );
    assert_eq!(
        metrics.get("trade_balance").map(String::as_str),
        Some("150000.00")
    );
    assert_eq!(
        metrics.get("equivalent_balance").map(String::as_str),
        Some("198750.42")
    );
    assert_eq!(
        metrics.get("cost_basis").map(String::as_str),
        Some("12350.00")
    );
    assert_eq!(
        metrics.get("valuation").map(String::as_str),
        Some("12099.25")
    );
    assert_eq!(
        metrics.get("unexecuted_value").map(String::as_str),
        Some("0.00")
    );
    // None arg defaults to ZUSD -> normalized USD.
    assert_eq!(metrics.get("asset").map(String::as_str), Some("USD"));
}

#[rstest]
#[tokio::test]
async fn test_spot_request_margin_metrics_passes_asset_param() {
    let server_state = Arc::new(TestServerState::default());
    let app = create_router(server_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let metrics = client.request_margin_metrics(Some("ZGBP")).await.unwrap();

    assert_eq!(metrics.get("asset").map(String::as_str), Some("GBP"));

    let body = server_state
        .last_trade_balance_body
        .lock()
        .await
        .clone()
        .expect("TradeBalance handler must capture request body");
    assert!(
        body.contains("asset=ZGBP"),
        "request body should propagate asset=ZGBP, received: {body}"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_raw_get_open_positions() {
    use nautilus_kraken::http::SpotOpenPositionsParams;

    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let result = client
        .get_open_positions(&SpotOpenPositionsParams::default())
        .await;
    assert!(result.is_ok(), "Failed to get open positions: {result:?}");

    let positions = result.unwrap();
    assert_eq!(positions.len(), 1);
    assert!(positions.contains_key("TF4RHX-FZPAS-ABCDEF"));

    let pos = positions.get("TF4RHX-FZPAS-ABCDEF").unwrap();
    assert_eq!(pos.pair, "XXBTZUSD");
    assert_eq!(pos.vol, "0.50000000");
    assert_eq!(pos.margin, "10000.00");
}

#[rstest]
#[tokio::test]
async fn test_spot_add_order_with_leverage() {
    let state = Arc::new(TestServerState::default());
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotRawHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let params = KrakenSpotAddOrderParamsBuilder::default()
        .pair("XBTUSD")
        .side(KrakenOrderSide::Buy)
        .order_type(KrakenOrderType::Limit)
        .volume("0.01")
        .price("50000")
        .leverage("3:1")
        .build()
        .unwrap();

    let result = client.add_order(&params).await;
    assert!(
        result.is_ok(),
        "Failed to add order with leverage: {result:?}"
    );

    let response = result.unwrap();
    assert_eq!(response.txid.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_trade_balance_error() {
    let state = Arc::new(TestServerState::default());
    state.trade_balance_error.store(true, Ordering::Relaxed);
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let result = client
        .request_account_state(account_id, AccountType::Margin, None)
        .await;

    assert!(
        result.is_err(),
        "TradeBalance failure in margin mode must propagate as Err"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_request_account_state_synthetic_margin_balance_error() {
    let state = Arc::new(TestServerState::default());
    *state.trade_balance_json.lock().await = Some(
        r#"{
            "error": [],
            "result": {
                "eb": "20000000000000000.00",
                "tb": "20000000000000000.00",
                "m": "1.00",
                "uv": "0.00",
                "n": "0.00",
                "c": "0.00",
                "v": "0.00",
                "e": "20000000000000000.00",
                "mf": "19999999999999999.00",
                "ml": "2000000000000000000.00"
            }
        }"#
        .to_string(),
    );
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let account_id = AccountId::new("KRAKEN-001");
    let result = client
        .request_account_state(account_id, AccountType::Margin, None)
        .await;

    let err = result.expect_err("synthetic margin balance failure must propagate as Err");
    assert!(
        err.to_string()
            .contains("Failed to build synthetic margin AccountBalance"),
        "unexpected error: {err}"
    );
}

fn spot_open_orders_json_for_pair(pair: &str) -> String {
    format!(
        r#"{{"error":[],"result":{{"open":{{"O26VBY-ISGAE-JP5TLU":{{"refid":null,"userref":0,"status":"open","opentm":1688583840.8648,"starttm":0,"expiretm":0,"descr":{{"pair":"{pair}","type":"buy","ordertype":"limit","price":"29500.0","price2":"0","leverage":"none","order":"buy 0.50000000 {pair} @ limit 29500.0","close":""}},"vol":"0.50000000","vol_exec":"0.00000000","cost":"0.00000","fee":"0.00000","price":"29500.0","stopprice":"0.00000","limitprice":"0.00000","misc":"","oflags":"fciq"}}}}}}}}"#
    )
}

fn spot_trades_history_json(pairs: &[&str]) -> String {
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

async fn legacy_pair_spot_client(addr: SocketAddr) -> KrakenSpotHttpClient {
    let client = KrakenSpotHttpClient::with_credentials(
        "test_api_key".to_string(),
        "dGVzdF9hcGlfc2VjcmV0X2Jhc2U2NA==".to_string(),
        KrakenEnvironment::Live,
        Some(format!("http://{addr}")),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instruments = client.request_instruments(None).await.unwrap();
    client.cache_instruments(&instruments);
    client
}

/// A scoped read must match the instrument the row resolves to, not its spelling.
///
/// Kraken keys this pair `XXBTZEUR`, which becomes the instrument `raw_symbol`, while `OpenOrders`
/// spells it `XBTEUR`. Comparing the cached `raw_symbol` against the row dropped the pair's own
/// orders, and a request for an instrument the client does not hold returned every instrument's.
#[rstest]
#[tokio::test]
async fn test_spot_scoped_order_reports_match_the_resolved_instrument() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);
    *state.open_orders_json.lock().await = Some(spot_open_orders_json_for_pair("XBTEUR"));

    let client = legacy_pair_spot_client(addr).await;
    let account = AccountId::new("KRAKEN-001");

    // Control: unscoped, the order is read. Without this the assertions below could all pass
    // because the server returned nothing.
    let control = client
        .request_order_status_reports(account, None, None, None, true)
        .await
        .unwrap();
    assert_eq!(control.len(), 1);
    assert_eq!(
        control[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );

    // Scoped to the pair itself: its own order must come back despite the two spellings.
    let scoped = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("BTC/EUR.KRAKEN")),
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1, "the pair's own order must be returned");
    assert_eq!(
        scoped[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );

    // Scoped to another instrument this client does hold: nothing matches.
    let other = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("BTC/USDT.KRAKEN")),
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert!(
        other.is_empty(),
        "another instrument must not match: {other:?}"
    );

    // Scoped to an instrument this client does not hold at all. Spot and futures ids share the
    // KRAKEN venue, so a futures id can reach the spot client.
    let absent = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert!(
        absent.is_empty(),
        "an instrument this client does not hold must match nothing: {absent:?}"
    );
}

/// The same rule for the closed-order read.
#[rstest]
#[tokio::test]
async fn test_spot_scoped_closed_order_reports_match_the_resolved_instrument() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);
    *state.open_orders_json.lock().await = Some(r#"{"error":[],"result":{"open":{}}}"#.to_string());

    let client = legacy_pair_spot_client(addr).await;
    let account = AccountId::new("KRAKEN-001");

    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTEUR", "XBTUSDT"]));
    let control = client
        .request_order_status_reports(account, None, None, None, false)
        .await
        .unwrap();
    assert_eq!(control.len(), 2, "control must read both closed orders");

    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTEUR", "XBTUSDT"]));
    let scoped = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("BTC/EUR.KRAKEN")),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(
        scoped[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );

    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTEUR", "XBTUSDT"]));
    let absent = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert!(absent.is_empty(), "not held must match nothing: {absent:?}");
}

/// The same rule for the fill read.
#[rstest]
#[tokio::test]
async fn test_spot_scoped_fill_reports_match_the_resolved_instrument() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);

    let client = legacy_pair_spot_client(addr).await;
    let account = AccountId::new("KRAKEN-001");

    *state.trades_history_json.lock().await =
        Some(spot_trades_history_json(&["XBTEUR", "XBTUSDT"]));
    let control = client
        .request_fill_reports(account, None, None, None)
        .await
        .unwrap();
    assert_eq!(control.len(), 2, "control must read both fills");

    *state.trades_history_json.lock().await =
        Some(spot_trades_history_json(&["XBTEUR", "XBTUSDT"]));
    let scoped = client
        .request_fill_reports(
            account,
            Some(InstrumentId::from("BTC/EUR.KRAKEN")),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(
        scoped[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );

    *state.trades_history_json.lock().await =
        Some(spot_trades_history_json(&["XBTEUR", "XBTUSDT"]));
    let absent = client
        .request_fill_reports(
            account,
            Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(absent.is_empty(), "not held must match nothing: {absent:?}");
}

/// Scoped reads must hold when instruments arrived through the cache APIs.
///
/// Such a client never sees the `AssetPairs` response, so its aliases can only come from the
/// instruments themselves. It must resolve an altname-spelled record, and must still return
/// nothing for an instrument it does not hold.
#[rstest]
#[tokio::test]
async fn test_spot_scoped_reads_hold_for_cache_supplied_instruments() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);
    *state.open_orders_json.lock().await = Some(spot_open_orders_json_for_pair("XBTUSDT"));

    let source = legacy_pair_spot_client(addr).await;
    let instruments = source.request_instruments(None).await.unwrap();

    // A second client fed only through the cache API, so it never sees the AssetPairs response.
    let client = KrakenSpotHttpClient::with_credentials(
        "test_api_key".to_string(),
        "dGVzdF9hcGlfc2VjcmV0X2Jhc2U2NA==".to_string(),
        KrakenEnvironment::Live,
        Some(format!("http://{addr}")),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();
    client.cache_instruments(&instruments);

    let account = AccountId::new("KRAKEN-001");

    // Control: the row is spelled with the key, which resolves without any alias.
    let control = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("BTC/USDT.KRAKEN")),
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        control.len(),
        1,
        "a cache-supplied client must still read its own instrument"
    );

    // An altname-spelled row must resolve too. `XXBTZEUR` is keyed one way and spelled `XBTEUR`
    // by OpenOrders, so the alias can only come from the instrument itself here.
    *state.open_orders_json.lock().await = Some(spot_open_orders_json_for_pair("XBTEUR"));
    let altname = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("BTC/EUR.KRAKEN")),
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        altname.len(),
        1,
        "a cache-supplied client must resolve an altname-spelled row"
    );
    assert_eq!(
        altname[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );

    let absent = client
        .request_order_status_reports(
            account,
            Some(InstrumentId::from("PI_XBTUSD.KRAKEN")),
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert!(
        absent.is_empty(),
        "not held must match nothing on a cache-supplied client: {absent:?}"
    );
}

/// An open order spelled with Kraken's altname must resolve to its instrument.
///
/// `AssetPairs` keys this pair `XXBTZEUR`, which becomes the instrument `raw_symbol`, while
/// `OpenOrders` reports it as `XBTEUR`. Without the alias lookup the report is dropped.
#[rstest]
#[tokio::test]
async fn test_spot_order_reports_resolve_altname_spelled_pair() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);
    *state.open_orders_json.lock().await = Some(spot_open_orders_json_for_pair("XBTEUR"));

    let client = legacy_pair_spot_client(addr).await;

    let reports = client
        .request_order_status_reports(AccountId::new("KRAKEN-001"), None, None, None, true)
        .await
        .expect("an altname-spelled order must resolve to its instrument");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );
}

/// A fill spelled with Kraken's altname must resolve the same way.
#[rstest]
#[tokio::test]
async fn test_spot_fill_reports_resolve_altname_spelled_pair() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);
    *state.trades_history_json.lock().await = Some(spot_trades_history_json(&["XBTEUR"]));

    let client = legacy_pair_spot_client(addr).await;

    let reports = client
        .request_fill_reports(AccountId::new("KRAKEN-001"), None, None, None)
        .await
        .expect("an altname-spelled fill must resolve to its instrument");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );
}

/// A trade row's `ordertype` is free text, so a page holding a stop-loss-limit fill beside a limit
/// fill yields both fill reports.
#[rstest]
#[tokio::test]
async fn test_spot_fill_reports_read_a_page_with_a_stop_limit_trade() {
    let (addr, state) = start_test_server().await;
    let mut page: Value =
        serde_json::from_str(&spot_trades_history_json(&["XBTUSDT", "XBTUSDT"])).unwrap();
    let stop_limit = &mut page["result"]["trades"]["TTRADE-0"];
    stop_limit["ordertype"] = Value::from("stop limit");
    stop_limit["tradeordertype"] = Value::from("stop_loss_limit");
    *state.trades_history_json.lock().await = Some(page.to_string());

    let client = legacy_pair_spot_client(addr).await;

    let reports = client
        .request_fill_reports(AccountId::new("KRAKEN-001"), None, None, None)
        .await
        .expect("a stop-loss-limit fill must not fail its page");

    let mut trade_ids: Vec<_> = reports.iter().map(|r| r.trade_id.as_str()).collect();
    trade_ids.sort_unstable();
    assert_eq!(trade_ids, ["TTRADE-0", "TTRADE-1"]);
}

/// A report the adapter cannot resolve must fail rather than vanish from a successful return.
///
/// A silently shorter list reads to reconciliation as "the order does not exist", which is a
/// worse outcome than a failed read.
#[rstest]
#[tokio::test]
async fn test_spot_order_reports_error_on_unresolvable_pair() {
    let (addr, state) = start_test_server().await;
    *state.open_orders_json.lock().await = Some(spot_open_orders_json_for_pair("NOSUCHPAIR"));

    let client = legacy_pair_spot_client(addr).await;

    let error = client
        .request_order_status_reports(AccountId::new("KRAKEN-001"), None, None, None, true)
        .await
        .expect_err("an unresolvable pair must not be dropped from a successful return");

    assert!(
        error
            .to_string()
            .contains("OpenOrders: instrument not in cache for pair NOSUCHPAIR"),
        "unexpected error: {error}"
    );
}

/// A historical fill whose instrument is gone must not withhold the fills that resolve.
///
/// Historical queries reach past the loaded instrument set routinely, so an unresolved row is
/// logged and skipped while the usable records are preserved.
#[rstest]
#[tokio::test]
async fn test_spot_fill_reports_preserve_records_around_unresolvable_historical_pair() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);

    let client = legacy_pair_spot_client(addr).await;

    // Control: the identical payload with both pairs resolvable returns both rows, which proves
    // the row dropped below is well-formed and is skipped only because its pair cannot resolve.
    *state.trades_history_json.lock().await =
        Some(spot_trades_history_json(&["XBTEUR", "XBTUSDT"]));
    let control = client
        .request_fill_reports(AccountId::new("KRAKEN-001"), None, None, None)
        .await
        .expect("control fills must resolve");
    assert_eq!(control.len(), 2);

    *state.trades_history_json.lock().await =
        Some(spot_trades_history_json(&["XBTEUR", "DELISTEDPAIR"]));
    let reports = client
        .request_fill_reports(AccountId::new("KRAKEN-001"), None, None, None)
        .await
        .expect("an unresolved historical fill must not fail the read");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );
}

/// The same contract for closed orders: warn on the unresolved row, return the rest.
#[rstest]
#[tokio::test]
async fn test_spot_closed_order_reports_preserve_records_around_unresolvable_historical_pair() {
    let (addr, state) = start_test_server().await;
    state.spot_asset_pairs_legacy.store(true, Ordering::Relaxed);
    *state.open_orders_json.lock().await = Some(r#"{"error":[],"result":{"open":{}}}"#.to_string());

    let client = legacy_pair_spot_client(addr).await;

    // Control, as above: both rows come back when both pairs resolve.
    *state.closed_orders_json.lock().await = Some(spot_closed_orders_json(&["XBTEUR", "XBTUSDT"]));
    let control = client
        .request_order_status_reports(AccountId::new("KRAKEN-001"), None, None, None, false)
        .await
        .expect("control closed orders must resolve");
    assert_eq!(control.len(), 2);

    *state.closed_orders_json.lock().await =
        Some(spot_closed_orders_json(&["XBTEUR", "DELISTEDPAIR"]));
    let reports = client
        .request_order_status_reports(AccountId::new("KRAKEN-001"), None, None, None, false)
        .await
        .expect("an unresolved historical order must not fail the read");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("BTC/EUR.KRAKEN")
    );
}

fn create_xbtusd_spot_instrument() -> (InstrumentId, InstrumentAny) {
    let instrument_id = InstrumentId::from("XBT/USD.KRAKEN");
    let inst = InstrumentAny::CurrencyPair(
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
    (instrument_id, inst)
}

#[rstest]
#[tokio::test]
async fn test_spot_margin_position_flat_when_fully_closed() {
    // When a margin position has been fully closed, Kraken removes it from OpenPositions.
    // request_position_status_reports must emit a FLAT report for the requested instrument.
    // Otherwise stale positions in the engine cannot be reconciled.
    use nautilus_model::{
        enums::{AccountType, PositionSide},
        identifiers::AccountId,
    };

    let state = Arc::new(TestServerState::default());
    state.open_positions_empty.store(true, Ordering::Relaxed);
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let instrument_id = InstrumentId::from("XBT/USD.KRAKEN");
    client.cache_instrument(InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new("XBTUSD"))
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
    ));

    let account_id = AccountId::new("KRAKEN-001");
    let reports = client
        .request_position_status_reports(
            account_id,
            Some(instrument_id),
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .expect("request_position_status_reports should not error");

    assert_eq!(
        reports.len(),
        1,
        "Expected one FLAT PositionStatusReport for closed position: {reports:?}"
    );
    let report = &reports[0];
    assert_eq!(report.instrument_id, instrument_id);
    assert!(
        report.quantity.is_zero(),
        "FLAT report quantity must be zero, received {}",
        report.quantity
    );
    assert_eq!(
        report.position_side,
        PositionSide::Flat,
        "FLAT report side must be Flat, received {:?}",
        report.position_side
    );
}

fn make_open_positions_json(lots: &[(&str, &str, Decimal, Decimal)]) -> String {
    let entries: Vec<String> = lots
        .iter()
        .map(|(pos_id, side, vol, vol_closed)| {
            format!(
                r#""{pos_id}": {{"ordertxid": "O-{pos_id}", "pair": "XXBTZUSD", "time": 1714500000.0, "type": "{side}", "ordertype": "market", "cost": "50000.00", "fee": "75.00", "vol": "{vol}", "vol_closed": "{vol_closed}", "margin": "10000.00"}}"#
            )
        })
        .collect();

    format!(r#"{{"error":[],"result":{{{}}}}}"#, entries.join(","))
}

fn make_open_positions_json_with_costs(lots: &[(&str, &str, &str, Decimal, Decimal)]) -> String {
    let entries: Vec<String> = lots
        .iter()
        .map(|(pos_id, side, cost, vol, vol_closed)| {
            format!(
                r#""{pos_id}": {{"ordertxid": "O-{pos_id}", "pair": "XXBTZUSD", "time": 1714500000.0, "type": "{side}", "ordertype": "market", "cost": "{cost}", "fee": "75.00", "vol": "{vol}", "vol_closed": "{vol_closed}", "margin": "10000.00"}}"#
            )
        })
        .collect();

    format!(r#"{{"error":[],"result":{{{}}}}}"#, entries.join(","))
}

async fn setup_margin_position_test(json: String) -> (KrakenSpotHttpClient, InstrumentId) {
    let state = Arc::new(TestServerState::default());
    *state.open_positions_json.lock().await = Some(json);
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    let (instrument_id, inst) = create_xbtusd_spot_instrument();
    client.cache_instrument(inst);

    (client, instrument_id)
}

/// A FIFO average must be marked so reconciliation never compares it with the cached one.
///
/// Buying 1 at 50,000 then 1 at 60,000 and closing 1 leaves Kraken reporting the surviving
/// 60,000 lot, while a netting position keeps the blended 55,000. Both are right under their own
/// convention, so the report has to say the average opens a position rather than matches one.
#[rstest]
#[tokio::test]
async fn test_spot_margin_position_entry_average_is_marked_opening_only() {
    use nautilus_model::{
        enums::{AccountType, AvgPxReconciliation},
        identifiers::AccountId,
    };

    // The 50,000 lot is fully closed, so Kraken drops it and reports only the 60,000 one.
    let (client, _instrument_id) = setup_margin_position_test(make_open_positions_json_with_costs(
        &[("LOT2", "buy", "60000.00", dec!(1.0), dec!(0.0))],
    ))
    .await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].avg_px_open, Some(dec!(60000)));
    assert_eq!(
        reports[0].avg_px_open_reconciliation,
        AvgPxReconciliation::OpeningOnly,
        "a FIFO average must not be compared with the cached netting average"
    );
}

/// Margin position reports must carry the entry average derived from `cost` and `vol`.
///
/// Reconciliation opens a reported position at its entry average, and refuses to invent one, so a
/// report without it can fail startup.
#[rstest]
#[tokio::test]
async fn test_spot_margin_position_reports_carry_the_entry_average() {
    use nautilus_model::{enums::AccountType, identifiers::AccountId};

    // Control: a single lot priced at 50,000 per unit.
    let (client, _instrument_id) = setup_margin_position_test(make_open_positions_json_with_costs(
        &[("LOT1", "buy", "50000.00", dec!(1.0), dec!(0.0))],
    ))
    .await;

    let control = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(control.len(), 1);
    assert_eq!(control[0].avg_px_open, Some(dec!(50000)));

    // Two lots at different prices: the average is weighted by the volume that remains open, so a
    // second lot at 60,000 moves it to 55,000 rather than leaving it at the first lot's price.
    let (client, _instrument_id) =
        setup_margin_position_test(make_open_positions_json_with_costs(&[
            ("LOT1", "buy", "50000.00", dec!(1.0), dec!(0.0)),
            ("LOT2", "buy", "60000.00", dec!(1.0), dec!(0.0)),
        ]))
        .await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].avg_px_open, Some(dec!(55000)));

    // A partially closed lot keeps its entry price: cost covers the original volume.
    let (client, _instrument_id) = setup_margin_position_test(make_open_positions_json_with_costs(
        &[("LOT1", "buy", "100000.00", dec!(2.0), dec!(1.0))],
    ))
    .await;

    let partial = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].avg_px_open, Some(dec!(50000)));

    // Opposing lots net to long, and the report carries the long side's average. Blending the
    // short lot in would report an entry the surviving exposure was never opened at.
    let (client, _instrument_id) =
        setup_margin_position_test(make_open_positions_json_with_costs(&[
            ("LOT1", "buy", "50000.00", dec!(1.0), dec!(0.0)),
            ("LOT2", "sell", "28000.00", dec!(0.4), dec!(0.0)),
        ]))
        .await;

    let netted = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(netted.len(), 1);
    assert_eq!(netted[0].avg_px_open, Some(dec!(50000)));
}

/// The entry average weights each lot by the volume that remains open, not by its original volume.
///
/// A lot half closed at 50,000 and a full lot at 60,000 leave one unit at the first price and three
/// at the second, so the report is long four at 57,500. Weighting by original volume would give
/// 56,000; counting the closed volume would misstate the quantity.
#[rstest]
#[tokio::test]
async fn test_spot_margin_position_entry_average_weights_unequal_remaining_volumes() {
    use nautilus_model::{
        enums::{AccountType, PositionSide},
        identifiers::AccountId,
    };

    let (client, instrument_id) =
        setup_margin_position_test(make_open_positions_json_with_costs(&[
            ("LOT1", "buy", "100000.00", dec!(2.0), dec!(1.0)),
            ("LOT2", "buy", "180000.00", dec!(3.0), dec!(0.0)),
        ]))
        .await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.position_side, PositionSide::Long);
    assert_eq!(report.quantity, Quantity::from("4"));
    assert_eq!(report.avg_px_open, Some(dec!(57500)));
}

/// A net-short position carries the short lots' entry average, with the long lot netted out.
///
/// Two units sold at 30,000 against half a unit bought at 50,000 net to short 1.5 at the short
/// side's 30,000; blending the long lot in would report an entry the exposure was never opened at.
#[rstest]
#[tokio::test]
async fn test_spot_margin_position_net_short_carries_the_short_entry_average() {
    use nautilus_model::{
        enums::{AccountType, PositionSide},
        identifiers::AccountId,
    };

    let (client, instrument_id) =
        setup_margin_position_test(make_open_positions_json_with_costs(&[
            ("LOT1", "sell", "60000.00", dec!(2.0), dec!(0.0)),
            ("LOT2", "buy", "25000.00", dec!(0.5), dec!(0.0)),
        ]))
        .await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.position_side, PositionSide::Short);
    assert_eq!(report.quantity, Quantity::from("1.5"));
    assert_eq!(report.avg_px_open, Some(dec!(30000)));
}

#[rstest]
#[tokio::test]
async fn test_spot_margin_position_opposing_lots_net_to_long() {
    use nautilus_model::{
        enums::{AccountType, PositionSide},
        identifiers::AccountId,
    };

    let json = make_open_positions_json(&[
        ("LOT1", "buy", dec!(1), Decimal::ZERO),
        ("LOT2", "sell", dec!(0.4), Decimal::ZERO),
    ]);
    let (client, instrument_id) = setup_margin_position_test(json).await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .expect("should not error");

    assert_eq!(reports.len(), 1);
    let r = &reports[0];
    assert_eq!(r.instrument_id, instrument_id);
    assert_eq!(r.position_side, PositionSide::Long);
    assert_eq!(r.quantity, Quantity::from("0.6"));
}

#[rstest]
#[tokio::test]
async fn test_spot_margin_position_opposing_lots_net_to_short() {
    use nautilus_model::{
        enums::{AccountType, PositionSide},
        identifiers::AccountId,
    };

    let json = make_open_positions_json(&[
        ("LOT1", "buy", dec!(0.3), Decimal::ZERO),
        ("LOT2", "sell", dec!(0.8), Decimal::ZERO),
    ]);
    let (client, instrument_id) = setup_margin_position_test(json).await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .expect("should not error");

    assert_eq!(reports.len(), 1);
    let r = &reports[0];
    assert_eq!(r.instrument_id, instrument_id);
    assert_eq!(r.position_side, PositionSide::Short);
    assert_eq!(r.quantity, Quantity::from("0.5"));
}

#[rstest]
#[tokio::test]
async fn test_spot_margin_position_opposing_lots_net_to_flat() {
    use nautilus_model::{
        enums::{AccountType, PositionSide},
        identifiers::AccountId,
    };

    let json = make_open_positions_json(&[
        ("LOT1", "buy", dec!(0.5), Decimal::ZERO),
        ("LOT2", "sell", dec!(0.5), Decimal::ZERO),
    ]);
    let (client, instrument_id) = setup_margin_position_test(json).await;

    let reports = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await
        .expect("should not error");

    assert_eq!(reports.len(), 1);
    let r = &reports[0];
    assert_eq!(r.instrument_id, instrument_id);
    assert_eq!(r.position_side, PositionSide::Flat);
    assert!(
        r.quantity.is_zero(),
        "expected zero qty, received {}",
        r.quantity
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_margin_position_bails_on_unknown_pair_when_cache_missing() {
    use nautilus_model::{enums::AccountType, identifiers::AccountId};

    let json = make_open_positions_json(&[("LOT1", "buy", dec!(1), Decimal::ZERO)]);

    let state = Arc::new(TestServerState::default());
    *state.open_positions_json.lock().await = Some(json);
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    wait_for_server(addr, "/0/public/Time").await;

    let client = KrakenSpotHttpClient::with_credentials(
        "test".to_string(),
        "test".to_string(),
        KrakenEnvironment::Live,
        Some(base_url),
        10,
        None,
        None,
        None,
        None,
        5,
    )
    .unwrap();

    // Unknown pair must cause an Err when no instrument is cached
    let result = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await;

    assert!(
        result.is_err(),
        "expected Err for unknown pair in cache, received Ok({:?})",
        result.ok()
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_margin_position_bails_on_unparsable_volume() {
    use nautilus_model::{enums::AccountType, identifiers::AccountId};

    let bad_json = r#"{"error":[],"result":{"LOT1":{"ordertxid":"O-LOT1","pair":"XXBTZUSD","time":1714500000.0,"type":"buy","ordertype":"market","cost":"50000.00","fee":"75.00","vol":"not_a_number","vol_closed":"0.0","margin":"10000.00"}}}"#.to_string();
    let (client, _) = setup_margin_position_test(bad_json).await;

    let result = client
        .request_position_status_reports(
            AccountId::new("KRAKEN-001"),
            None,
            AccountType::Margin,
            false,
            ustr::Ustr::from("USDT"),
        )
        .await;

    assert!(
        result.is_err(),
        "expected Err for unparsable volume, received Ok({:?})",
        result.ok()
    );
}
