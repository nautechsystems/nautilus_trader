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

//! Integration tests for Hyperliquid data client components.
//!
//! These tests focus on HTTP data endpoints, combined HTTP+WS functionality,
//! and full `HyperliquidDataClient` lifecycle including connection, subscription,
//! and event emission.
//! Note: WebSocket subscription tests are in websocket.rs (50+ tests).

use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::Duration,
};

use ahash::AHashSet;
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::post,
};
use futures_util::StreamExt;
use jiff::Timestamp;
use log::{Level, LevelFilter, Log, Metadata, Record};
use nautilus_common::{
    actor::{DataActor, DataActorConfig, DataActorCore},
    clients::DataClient,
    config::ConfigError,
    enums::Environment,
    live::{
        dst::time::Instant,
        runner::{replace_system_event_sender, set_data_event_sender},
    },
    messages::{
        DataEvent, DataResponse, SystemEvent,
        data::{
            DataResponseEnvelope, RequestBars, RequestBookSnapshot, RequestCustomData,
            RequestFundingRates, RequestInstrument, RequestInstruments, RequestTrades,
            SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth, SubscribeCustomData,
            SubscribeInstrument, SubscribeInstrumentStatus, SubscribeMarkPrices, SubscribeQuotes,
            SubscribeTrades, SubscriptionError, UnsubscribeBars, UnsubscribeBookDeltas,
            UnsubscribeBookDepth, UnsubscribeCustomData, UnsubscribeInstrumentStatus,
            UnsubscribeMarkPrices, UnsubscribeQuotes,
        },
        system::SocketState,
    },
    nautilus_actor,
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_live::{
    SocketReconnectRegistry, SocketReconnectRequestOutcome,
    node::{LiveNode, LiveNodeHandle},
};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, CustomData, Data, DataType, FundingRateUpdate, InstrumentStatus,
        OrderBookDeltas, OrderBookDepth,
    },
    enums::{AssetClass, BookAction, BookType, MarketStatusAction, RecordFlag},
    identifiers::{ActorId, ClientId, InstrumentId, Symbol, TraderId},
    instruments::{BinaryOption, Instrument, InstrumentAny},
    types::{Currency, Price, Quantity},
};
use nautilus_network::{
    TransportError,
    http::{HttpClient, Method},
};
use nautilus_testkit::clock::with_clock_hold;
use parking_lot::Mutex;
#[cfg(feature = "python")]
use pyo3::{
    Py, Python,
    types::{PyDict, PyDictMethods},
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use ustr::Ustr;

use crate::{
    book::recovery::tests::spawn_claimed_recovery,
    common::{
        consts::{ASSET_INDEX_INFO_KEY, HYPERLIQUID_CLIENT_ID, HYPERLIQUID_VENUE},
        enums::HyperliquidEnvironment,
    },
    config::{HyperliquidBookFeed, HyperliquidDataClientConfig},
    data::{HyperliquidDataClient, MarketDataChannel},
    data_types::{
        HyperliquidAllDexsAssetCtxs, HyperliquidAllMids, HyperliquidOpenInterest,
        HyperliquidPublicTrade, HyperliquidTwapHistory, HyperliquidTwapSliceFill,
    },
    factories::HyperliquidDataClientFactory,
    http::{
        client::HyperliquidHttpClient,
        error::Error,
        models::{HyperliquidL2Book, PerpMeta},
        query::InfoRequest,
    },
};

#[derive(Clone, Default)]
struct TestServerState {
    reject_info_requests: Arc<tokio::sync::Mutex<bool>>,
    serve_outcome_meta: bool,
    spot_meta: Option<Value>,
    spot_meta_unavailable: Arc<tokio::sync::Mutex<bool>>,
    hip3_collateral_token: Arc<tokio::sync::Mutex<Option<u32>>>,
    info_request_count: Arc<tokio::sync::Mutex<usize>>,
    all_perp_metas_request_count: Arc<tokio::sync::Mutex<usize>>,
    last_request_type: Arc<tokio::sync::Mutex<Option<String>>>,
    candle_snapshot: Option<Value>,
    candle_snapshot_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    funding_history: Option<Arc<InterruptedFundingHistory>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscriptions: Arc<tokio::sync::Mutex<Vec<Value>>>,
    // Drops the connection that waits on it, so the client reconnects and replays
    disconnects: Arc<tokio::sync::Notify>,
    // Sends one `allMids` frame for each feed subscribed on the connection
    all_mids_updates: Arc<tokio::sync::Notify>,
    asset_context_updates: Arc<tokio::sync::Notify>,
    bbo_updates: Arc<tokio::sync::Notify>,
    compact_updates: Arc<tokio::sync::Notify>,
    compact_messages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    next_compact_snapshot: Arc<tokio::sync::Mutex<Option<Value>>>,
    gate_bbo_messages: Arc<tokio::sync::Mutex<bool>>,
    initial_bbo_message: Arc<tokio::sync::Notify>,
    healing_bbo_message: Arc<tokio::sync::Notify>,
    withhold_l2_book: Arc<tokio::sync::Mutex<bool>>,
    withhold_next_l2_book: Arc<tokio::sync::Mutex<bool>>,
    // When set, `l2Book` frames carry a timestamp the adapter cannot convert
    invalid_l2_book: Arc<tokio::sync::Mutex<bool>>,
    recent_trades_response: Option<(StatusCode, Value)>,
    recent_trades_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    // When set, the standard perp dex lists `NEWCOIN` after its fixture assets to
    // emulate a market listed after the client connected.
    new_perp_listed: Arc<tokio::sync::Mutex<bool>>,
    // When set, `allPerpMetas` responds with HTTP 500 so the client falls back to
    // the standard-dex-only `meta` endpoint.
    all_perp_metas_unavailable: Arc<tokio::sync::Mutex<bool>>,
    // When set, the standard perp dex lists BTC with a coarser size precision to
    // emulate the venue changing a definition between two fetches.
    btc_size_decimals_changed: Arc<tokio::sync::Mutex<bool>>,
    // When set, the standard perp dex flags BTC with `isDelisted`.
    btc_delisted: Arc<tokio::sync::Mutex<bool>>,
    // When set, the next `allPerpMetas` response is built, then held after
    // notifying `all_perp_metas_held` until `all_perp_metas_release` fires.
    hold_next_all_perp_metas: Arc<tokio::sync::Mutex<bool>>,
    all_perp_metas_held: Arc<tokio::sync::Notify>,
    all_perp_metas_release: Arc<tokio::sync::Notify>,
    // When set, `candleSnapshot` waits until the server has a trades subscription,
    // then responds with HTTP 422 to fail a request while it seeds that subscription.
    fail_candles_after_trades_subscription: Arc<tokio::sync::Mutex<bool>>,
}

struct InterruptedFundingHistory {
    rows: Vec<Value>,
    requests: Mutex<Vec<Value>>,
    next_page_requested: tokio::sync::Notify,
    next_page_release: Option<tokio::sync::Notify>,
}

impl InterruptedFundingHistory {
    async fn respond(&self, request: Value) -> Response {
        let is_first = {
            let mut requests = self.requests.lock();
            requests.push(request);
            requests.len() == 1
        };

        if is_first {
            return Json(&self.rows).into_response();
        }

        self.next_page_requested.notify_one();

        if let Some(release) = &self.next_page_release {
            release.notified().await;
        }

        (
            StatusCode::SERVICE_UNAVAILABLE,
            "funding history unavailable",
        )
            .into_response()
    }
}

impl TestServerState {
    async fn withhold_book_snapshot(&self) -> bool {
        *self.withhold_l2_book.lock().await
            || std::mem::take(&mut *self.withhold_next_l2_book.lock().await)
    }
}

#[derive(Default)]
struct CapturingWarnLogger {
    messages: Mutex<Vec<String>>,
}

impl CapturingWarnLogger {
    fn clear(&self) {
        self.messages.lock().clear();
    }

    fn messages(&self) -> Vec<String> {
        self.messages.lock().clone()
    }
}

impl Log for CapturingWarnLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Warn
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.messages.lock().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static CAPTURING_WARN_LOGGER: OnceLock<CapturingWarnLogger> = OnceLock::new();
static STALE_LOG_CAPTURE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

async fn lock_stale_log_capture() -> tokio::sync::MutexGuard<'static, ()> {
    STALE_LOG_CAPTURE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn install_capturing_warn_logger() -> &'static CapturingWarnLogger {
    let logger = CAPTURING_WARN_LOGGER.get_or_init(CapturingWarnLogger::default);
    let _ = log::set_logger(logger);
    log::set_max_level(LevelFilter::Warn);
    logger.clear();
    logger
}

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

// Minimal spot meta fixture: one canonical USDC token + one canonical
// PURR token, quoted pair PURR/USDC, so the instrument provider
// bootstraps a `PURR-USDC-SPOT` CurrencyPair instrument.
fn spot_meta_fixture() -> Value {
    json!({
        "tokens": [
            {"name": "USDC", "szDecimals": 6, "weiDecimals": 6, "index": 0, "tokenId": "0x1", "isCanonical": true},
            {"name": "PURR", "szDecimals": 0, "weiDecimals": 5, "index": 1, "tokenId": "0x2", "isCanonical": true},
            {"name": "USDH", "szDecimals": 2, "weiDecimals": 8, "index": 360, "tokenId": "0x168", "isCanonical": true},
        ],
        "universe": [
            {"name": "PURR/USDC", "tokens": [1, 0], "index": 0, "isCanonical": true},
        ]
    })
}

async fn standard_perp_meta(state: &TestServerState) -> Value {
    let mut meta = load_json("http_meta_perp_sample.json");

    if *state.new_perp_listed.lock().await {
        meta["universe"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "NEWCOIN", "szDecimals": 2, "maxLeverage": 5}));
    }

    if *state.btc_size_decimals_changed.lock().await {
        meta["universe"][0]["szDecimals"] = json!(4);
    }

    if *state.btc_delisted.lock().await {
        meta["universe"][0]["isDelisted"] = json!(true);
    }

    meta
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
    // release the counter at once, a guard held for the whole handler would
    // serialize concurrent requests and hide ordering races between them
    *state.info_request_count.lock().await += 1;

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
        .unwrap_or("")
        .to_string();

    *state.last_request_type.lock().await = Some(request_type.clone());

    if *state.reject_info_requests.lock().await {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }

    match request_type.as_str() {
        "meta" => Json(standard_perp_meta(&state).await).into_response(),
        "allPerpMetas" => {
            *state.all_perp_metas_request_count.lock().await += 1;
            if *state.all_perp_metas_unavailable.lock().await {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "allPerpMetas unavailable"})),
                )
                    .into_response();
            }
            let standard_meta = standard_perp_meta(&state).await;
            let collateral_token = state.hip3_collateral_token.lock().await.unwrap_or(360);
            let hip3_meta = json!({
                "collateralToken": collateral_token,
                "universe": [
                    {"name": "xyz:XYZ100", "szDecimals": 4, "maxLeverage": 30, "growthMode": "enabled"},
                    {"name": "xyz:TSLA", "szDecimals": 3, "maxLeverage": 10, "growthMode": "enabled", "marginMode": "strictIsolated"},
                    {"name": "xyz:NVDA", "szDecimals": 3, "maxLeverage": 20}
                ]
            });
            // the body is built before holding, so a held response carries the
            // definitions as they were when the request arrived
            if std::mem::take(&mut *state.hold_next_all_perp_metas.lock().await) {
                state.all_perp_metas_held.notify_one();
                state.all_perp_metas_release.notified().await;
            }

            Json(json!([standard_meta, hip3_meta])).into_response()
        }
        "perpDexs" => Json(json!([null, {"name": "xyz"}])).into_response(),
        "metaAndAssetCtxs" => {
            let meta = load_json("http_meta_perp_sample.json");
            Json(json!([meta, []])).into_response()
        }
        "spotMeta" if *state.spot_meta_unavailable.lock().await => {
            axum::http::StatusCode::BAD_REQUEST.into_response()
        }
        "spotMeta" => Json(state.spot_meta.unwrap_or_else(spot_meta_fixture)).into_response(),
        "spotMetaAndAssetCtxs" => Json(json!([spot_meta_fixture(), []])).into_response(),
        "outcomeMeta" if state.serve_outcome_meta => {
            Json(load_json("http_outcome_meta.json")).into_response()
        }
        "fundingHistory" => match state.funding_history {
            Some(history) => history.respond(request_body).await,
            None => Json(load_json("http_funding_history.json")).into_response(),
        },
        "l2Book" => {
            let book = load_json("http_l2_book_btc.json");
            Json(book).into_response()
        }
        "recentTrades" => {
            state.recent_trades_requests.lock().await.push(request_body);

            if let Some((status, body)) = state.recent_trades_response {
                return (status, Json(body)).into_response();
            }
            Json(load_json("http_recent_trades_btc.json")).into_response()
        }
        "candleSnapshot" if *state.fail_candles_after_trades_subscription.lock().await => {
            wait_until_async(
                || {
                    let state = state.clone();
                    async move {
                        state.subscriptions.lock().await.iter().any(|subscription| {
                            subscription.get("type").and_then(|value| value.as_str())
                                == Some("trades")
                        })
                    }
                },
                Duration::from_secs(5),
            )
            .await;
            (
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "candleSnapshot unavailable"})),
            )
                .into_response()
        }
        "candleSnapshot" => {
            state
                .candle_snapshot_requests
                .lock()
                .await
                .push(request_body);

            let candles = state.candle_snapshot.unwrap_or_else(|| {
                json!([
                    {
                        "t": 1_703_875_200_000_u64,
                        "T": 1_703_875_259_999_u64,
                        "s": "BTC",
                        "i": "1m",
                        "o": "98450.00",
                        "c": "98460.00",
                        "h": "98470.00",
                        "l": "98440.00",
                        "v": "100.5",
                        "n": 50
                    },
                    {
                        "t": 4_102_444_800_000_u64,
                        "T": 4_102_444_859_999_u64,
                        "s": "BTC",
                        "i": "1m",
                        "o": "98460.00",
                        "c": "98470.00",
                        "h": "98480.00",
                        "l": "98450.00",
                        "v": "200.5",
                        "n": 60
                    }
                ])
            });

            Json(candles).into_response()
        }
        "clearinghouseState" => Json(json!({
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
        .into_response(),
        _ => Json(json!({})).into_response(),
    }
}

async fn handle_health() -> impl IntoResponse {
    axum::http::StatusCode::OK
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/info", post(handle_info))
        .route("/health", axum::routing::get(handle_health))
        .route("/ws", axum::routing::get(handle_ws_upgrade))
        .with_state(state)
}

async fn start_mock_server(state: TestServerState) -> SocketAddr {
    serve_test_router(create_test_router(state)).await
}

async fn serve_test_router(router: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/health").await;
    addr
}

struct TestHttpClient {
    client: HttpClient,
    base_url: String,
}

impl TestHttpClient {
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

    async fn send_info_request(&self, request: &InfoRequest) -> Result<Value, String> {
        let url = format!("{}/info", self.base_url);
        let body = serde_json::to_vec(request).map_err(|e| e.to_string())?;

        let response = self
            .client
            .request(Method::POST, url, None, None, Some(body), None, None)
            .await
            .map_err(|e| e.to_string())?;

        if !response.status.is_success() {
            return Err(format!("HTTP error: {:?}", response.status));
        }

        serde_json::from_slice(&response.body).map_err(|e| e.to_string())
    }

    async fn info_meta(&self) -> Result<PerpMeta, String> {
        let request = InfoRequest::meta();
        let value = self.send_info_request(&request).await?;
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    async fn info_l2_book(&self, coin: &str) -> Result<HyperliquidL2Book, String> {
        let request = InfoRequest::l2_book(coin);
        let value = self.send_info_request(&request).await?;
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    async fn info_clearinghouse_state(&self, user: &str) -> Result<Value, String> {
        let request = InfoRequest::clearinghouse_state(user);
        self.send_info_request(&request).await
    }
}

#[rstest]
#[tokio::test]
async fn test_fetch_instruments_via_meta() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));
    let meta = client.info_meta().await.unwrap();

    assert!(!meta.universe.is_empty());
    assert_eq!(*state.info_request_count.lock().await, 1);
    assert_eq!(
        *state.last_request_type.lock().await,
        Some("meta".to_string())
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_orderbook_snapshot() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));
    let book = client.info_l2_book("BTC").await.unwrap();

    assert_eq!(book.coin, "BTC");
    assert_eq!(book.levels.len(), 2); // bids and asks
    assert_eq!(
        *state.last_request_type.lock().await,
        Some("l2Book".to_string())
    );
}

#[rstest]
#[tokio::test]
async fn test_fetch_account_state() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));
    let account = client
        .info_clearinghouse_state("0x1234567890123456789012345678901234567890")
        .await
        .unwrap();

    assert!(account.get("marginSummary").is_some());
    assert_eq!(
        *state.last_request_type.lock().await,
        Some("clearinghouseState".to_string())
    );
}

#[rstest]
#[tokio::test]
async fn test_multiple_sequential_requests() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));

    client.info_meta().await.unwrap();
    client.info_l2_book("BTC").await.unwrap();
    client.info_l2_book("ETH").await.unwrap();

    assert_eq!(*state.info_request_count.lock().await, 3);
}

#[rstest]
#[tokio::test]
async fn test_parallel_requests() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));

    let (r1, r2, r3) = tokio::join!(
        client.info_meta(),
        client.info_l2_book("BTC"),
        client.info_l2_book("ETH"),
    );

    assert!(r1.is_ok());
    assert!(r2.is_ok());
    assert!(r3.is_ok());
    assert_eq!(*state.info_request_count.lock().await, 3);
}

#[rstest]
#[tokio::test]
async fn test_orderbook_structure() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));
    let book = client.info_l2_book("BTC").await.unwrap();

    assert_eq!(book.coin, "BTC");
    assert_eq!(book.levels.len(), 2);

    let bids = &book.levels[0];
    let asks = &book.levels[1];

    assert!(!bids.is_empty());
    assert!(!asks.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_meta_universe_structure() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;

    let client = TestHttpClient::new(format!("http://{addr}"));
    let meta = client.info_meta().await.unwrap();

    let names: Vec<&str> = meta.universe.iter().map(|u| u.name.as_str()).collect();
    assert!(names.contains(&"BTC"));
    assert!(names.contains(&"ETH"));
    assert!(names.contains(&"ATOM"));
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws_socket(socket, state))
}

async fn handle_ws_socket(mut socket: WebSocket, state: TestServerState) {
    let mut all_mids = Vec::new();

    loop {
        let message = tokio::select! {
            message = socket.next() => message,
            () = state.disconnects.notified() => break,
            () = state.all_mids_updates.notified() => {
                for subscription in &all_mids {
                    let message = all_mids_message(subscription);
                    socket.send(Message::Text(message.to_string().into())).await.unwrap();
                }
                continue;
            }
            () = state.asset_context_updates.notified() => {
                if socket
                    .send(Message::Text(active_asset_ctx_message().to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }

                continue;
            }
            () = state.bbo_updates.notified() => {
                if socket
                    .send(Message::Text(bbo_message().to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }

                continue;
            }
            () = state.compact_updates.notified() => {
                let messages = std::mem::take(&mut *state.compact_messages.lock().await);
                for message in messages {
                    socket.send(Message::Text(message.to_string().into())).await.unwrap();
                }
                continue;
            }
        };

        let Some(message) = message else { break };
        let Ok(message) = message else { break };

        match message {
            Message::Text(text) => {
                if let Ok(payload) = serde_json::from_str::<Value>(&text) {
                    let method = payload.get("method").and_then(|m| m.as_str());

                    match method {
                        Some("ping") => {
                            let pong = json!({"channel": "pong"});

                            if socket
                                .send(Message::Text(pong.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Some("subscribe") => {
                            if let Some(subscription) = payload.get("subscription") {
                                state.subscriptions.lock().await.push(subscription.clone());
                                let sub_type = subscription
                                    .get("type")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("");

                                let data_msg = match sub_type {
                                    "trades" => Some(json!({
                                        "channel": "trades",
                                        "data": [{
                                            "coin": "BTC",
                                            "side": "B",
                                            "px": "98450.00",
                                            "sz": "0.5",
                                            "hash": "0xabc123",
                                            "time": 1_703_875_200_000_u64,
                                            "tid": 100_001_u64,
                                            "users": ["0xbuyer", "0xseller"]
                                        }]
                                    })),
                                    "bbo" => {
                                        if *state.gate_bbo_messages.lock().await {
                                            let bbo_subscription_count = state
                                                .subscriptions
                                                .lock()
                                                .await
                                                .iter()
                                                .filter(|subscription| {
                                                    subscription.get("type").and_then(Value::as_str)
                                                        == Some("bbo")
                                                })
                                                .count();

                                            if bbo_subscription_count == 1 {
                                                state.initial_bbo_message.notified().await;
                                            } else {
                                                // Gate every post-initial BBO message so later
                                                // resubscriptions cannot heal the stream early.
                                                state.healing_bbo_message.notified().await;
                                            }
                                        }

                                        Some(bbo_message())
                                    }
                                    "l2Book" => l2_book_message(&state).await,
                                    "l2" => {
                                        let ack = json!({"channel":"subscriptionResponse", "data":{
                                            "method":"subscribe", "subscription":subscription,
                                        }});
                                        socket
                                            .send(Message::Text(ack.to_string().into()))
                                            .await
                                            .unwrap();

                                        if state.withhold_book_snapshot().await {
                                            None
                                        } else {
                                            Some(
                                                state
                                                    .next_compact_snapshot
                                                    .lock()
                                                    .await
                                                    .take()
                                                    .unwrap_or_else(|| {
                                                        compact_snapshot(
                                                            subscription["c"].as_str().unwrap(),
                                                        )
                                                    }),
                                            )
                                        }
                                    }
                                    "allMids" => {
                                        all_mids.push(subscription.clone());
                                        Some(all_mids_message(subscription))
                                    }
                                    "activeAssetCtx" => Some(active_asset_ctx_message()),
                                    "allDexsAssetCtxs" => {
                                        Some(load_json("ws_all_dexs_asset_ctxs.json"))
                                    }
                                    "userTwapHistory" => {
                                        Some(load_json("ws_user_twap_history.json"))
                                    }
                                    "userTwapSliceFills" => {
                                        Some(load_json("ws_user_twap_slice_fills.json"))
                                    }
                                    _ => Some(json!({"channel": sub_type, "data": {}})),
                                };

                                if let Some(data_msg) = data_msg
                                    && socket
                                        .send(Message::Text(data_msg.to_string().into()))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Some("unsubscribe") => {
                            if let Some(subscription) = payload.get("subscription") {
                                state
                                    .unsubscriptions
                                    .lock()
                                    .await
                                    .push(subscription.clone());
                                all_mids.retain(|active| active != subscription);

                                if subscription["type"] == "l2" {
                                    let ack = json!({"channel":"subscriptionResponse", "data":{
                                        "method":"unsubscribe", "subscription":subscription,
                                    }});
                                    socket
                                        .send(Message::Text(ack.to_string().into()))
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                        _ => {}
                    }
                }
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
}

fn all_mids_message(subscription: &Value) -> Value {
    load_json(match subscription["dex"].as_str() {
        None => "ws_allmids.json",
        Some("xyz") => "ws_allmids_xyz.json",
        Some(dex) => panic!("unexpected test DEX {dex}"),
    })
}

fn active_asset_ctx_message() -> Value {
    json!({
        "channel": "activeAssetCtx",
        "data": {
            "coin": "BTC",
            "ctx": {
                "dayNtlVlm": "1000000.0",
                "prevDayPx": "97000.0",
                "markPx": "98455.5",
                "midPx": "98455.0",
                "impactPxs": ["98454.0", "98456.0"],
                "dayBaseVlm": "100.0",
                "funding": "0.0001",
                "openInterest": "1500.0",
                "oraclePx": "98460.0",
                "premium": "-0.0001"
            }
        }
    })
}

async fn l2_book_message(state: &TestServerState) -> Option<Value> {
    if state.withhold_book_snapshot().await {
        return None;
    }

    let mut book_data = load_json("ws_book_data.json");

    if *state.invalid_l2_book.lock().await {
        book_data["time"] = json!(u64::MAX);
    }

    Some(json!({"channel": "l2Book", "data": book_data}))
}

fn compact_snapshot(coin: &str) -> Value {
    let bids: Vec<_> = (0..20)
        .map(|index| {
            json!({
                "px":(100 - index).to_string(), "sz":"1", "n":3,
            })
        })
        .collect();
    let asks: Vec<_> = (0..20)
        .map(|index| {
            json!({
                "px":(101 + index).to_string(), "sz":"1", "n":3,
            })
        })
        .collect();
    json!({"channel":"l2", "data":{"s":{
        "coin":coin,"time":1_703_875_200_000_u64,"levels":[bids,asks],
    }}})
}

fn compact_replacement_snapshot() -> Value {
    let mut snapshot = compact_snapshot("BTC");
    snapshot["data"]["s"]["time"] = json!(1_703_875_201_000_u64);
    snapshot["data"]["s"]["levels"][0][0]["sz"] = json!("7");
    snapshot["data"]["s"]["levels"][1][0]["sz"] = json!("3");
    snapshot
}

fn compact_update(coin: &str, time: u64, removed: &Value, levels: &Value) -> Value {
    use std::io::Write;

    use base64::{Engine, engine::general_purpose::STANDARD};
    use flate2::{Compression, write::DeflateEncoder};

    let update = json!({"c":coin,"t":time,"r":removed,"l":levels});
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(update.to_string().as_bytes()).unwrap();
    json!({"channel":"l2","data":{"c":STANDARD.encode(encoder.finish().unwrap())}})
}

async fn recv_compact_snapshot(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    instrument_id: InstrumentId,
) -> OrderBookDeltas {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::BookDeltas(deltas)) =
                rx.recv().await.expect("data channel closed")
                && deltas.instrument_id == instrument_id
            {
                return *deltas;
            }
        }
    })
    .await
    .expect("missing reconstructed compact snapshot")
}

async fn recv_compact_depth_only(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    instrument_id: InstrumentId,
) -> Box<OrderBookDepth> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("data channel closed") {
                DataEvent::Data(Data::BookDepth(depth)) if depth.instrument_id == instrument_id => {
                    return depth;
                }
                DataEvent::Data(Data::BookDeltas(deltas))
                    if deltas.instrument_id == instrument_id =>
                {
                    panic!("deltas emitted without a delta subscription");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("compact depth did not arrive")
}

fn bbo_message() -> Value {
    json!({
        "channel": "bbo",
        "data": {
            "coin": "BTC",
            "time": 1_703_875_200_000_u64,
            "bbo": [
                {"px": "98450.00", "sz": "1.5", "n": 3},
                {"px": "98451.00", "sz": "2.0", "n": 2}
            ]
        }
    })
}

fn create_data_client_config(addr: SocketAddr) -> HyperliquidDataClientConfig {
    HyperliquidDataClientConfig {
        base_url_http: Some(format!("http://{addr}/info")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        environment: HyperliquidEnvironment::Mainnet,
        ..HyperliquidDataClientConfig::default()
    }
}

fn all_mids_data_type(metadata: Option<Value>, identifier: Option<&str>) -> DataType {
    DataType::new(
        "HyperliquidAllMids",
        metadata.map(|metadata| serde_json::from_value(metadata).unwrap()),
        identifier.map(ToString::to_string),
    )
}

fn custom_data_subscription(data_type: DataType) -> SubscribeCustomData {
    SubscribeCustomData::new(
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn custom_data_unsubscription(data_type: DataType) -> UnsubscribeCustomData {
    UnsubscribeCustomData::new(
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn open_interest_data_type(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "HyperliquidOpenInterest",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn public_trade_data_type(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "HyperliquidPublicTrade",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn twap_history_data_type(user: &str) -> DataType {
    let metadata = Params::new(
        [(
            "user".to_string(),
            serde_json::Value::String(user.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "HyperliquidTwapHistory",
        Some(metadata),
        Some(user.to_string()),
    )
}

fn twap_slice_fill_data_type(user: &str) -> DataType {
    let metadata = Params::new(
        [(
            "user".to_string(),
            serde_json::Value::String(user.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "HyperliquidTwapSliceFill",
        Some(metadata),
        Some(user.to_string()),
    )
}

fn twap_fixture_user(filename: &str) -> String {
    load_json(filename)["data"]["user"]
        .as_str()
        .expect("TWAP fixture missing user")
        .to_string()
}

async fn drain_initial_events(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("data event sender closed");

            if matches!(event, DataEvent::Data(Data::Instrument(_))) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for instrument bootstrap");

    while rx.try_recv().is_ok() {}
}

async fn recv_until_response(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> Vec<DataEvent> {
    let mut events = Vec::new();
    recv_until_responses(rx, &mut events, 1).await;
    events
}

async fn recv_until_responses(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    events: &mut Vec<DataEvent>,
    responses: usize,
) {
    while events
        .iter()
        .filter(|event| matches!(event, DataEvent::Response(_)))
        .count()
        < responses
    {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout waiting for response")
            .expect("channel closed");
        events.push(event);
    }
}

fn btc_instrument_request() -> RequestInstrument {
    RequestInstrument::new(
        InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"),
        None,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn instruments_request() -> RequestInstruments {
    RequestInstruments::new(
        None,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        Some(*HYPERLIQUID_VENUE),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

// A market listed after connect must be published before the response, so the
// execution client holds its asset index by the time a strategy can act on it.
fn assert_new_listing_published_before_response(events: &[DataEvent]) {
    let (response, published) = events.split_last().unwrap();
    assert!(
        matches!(response, DataEvent::Response(_)),
        "Expected response last, was: {response:?}"
    );

    let new_listing = published
        .iter()
        .find_map(|event| match event {
            DataEvent::Data(Data::Instrument(instrument))
                if instrument.id() == InstrumentId::from("NEWCOIN-USD-PERP.HYPERLIQUID") =>
            {
                Some(instrument)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("NEWCOIN not published before response: {published:?}"));

    // the standard dex lists NEWCOIN after its three fixture assets
    assert_eq!(
        new_listing
            .info()
            .and_then(|info| info.get_u64(ASSET_INDEX_INFO_KEY)),
        Some(3),
    );
}

async fn wait_for_open_interest_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    instrument_id: InstrumentId,
    data_type: DataType,
) {
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|event| is_open_interest_event(event, instrument_id, &data_type));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_public_trade_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    instrument_id: InstrumentId,
    data_type: DataType,
) {
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|event| is_public_trade_event(event, instrument_id, &data_type));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_twap_history_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    data_type: DataType,
) {
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|event| is_twap_history_event(event, &data_type));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_twap_slice_fill_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    data_type: DataType,
) {
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|event| is_twap_slice_fill_event(event, &data_type));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_quote_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) {
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|event| matches!(event, DataEvent::Data(Data::Quote(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_open_interest_event_after_asset_context_update(
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    instrument_id: InstrumentId,
    data_type: DataType,
) {
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|event| is_open_interest_event(event, instrument_id, &data_type));

            if !found {
                state.asset_context_updates.notify_one();
            }

            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

fn is_open_interest_event(
    event: DataEvent,
    instrument_id: InstrumentId,
    data_type: &DataType,
) -> bool {
    let DataEvent::Data(Data::Custom(custom)) = event else {
        return false;
    };

    custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidOpenInterest>()
        .is_some_and(|open_interest| {
            open_interest.instrument_id == instrument_id
                && open_interest.open_interest.to_string() == "1500.0"
                && custom.data_type == *data_type
        })
}

fn is_public_trade_event(
    event: DataEvent,
    instrument_id: InstrumentId,
    data_type: &DataType,
) -> bool {
    let DataEvent::Data(Data::Custom(custom)) = event else {
        return false;
    };

    custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidPublicTrade>()
        .is_some_and(|trade| {
            trade.instrument_id == instrument_id
                && trade.trade_id == "100001"
                && custom.data_type == *data_type
        })
}

fn is_twap_history_event(event: DataEvent, data_type: &DataType) -> bool {
    let DataEvent::Data(Data::Custom(custom)) = event else {
        return false;
    };

    custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidTwapHistory>()
        .is_some_and(|history| {
            history.user == data_type.identifier().unwrap_or_default()
                && history.is_snapshot
                && custom.data_type == *data_type
        })
}

fn is_twap_slice_fill_event(event: DataEvent, data_type: &DataType) -> bool {
    let DataEvent::Data(Data::Custom(custom)) = event else {
        return false;
    };

    custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidTwapSliceFill>()
        .is_some_and(|fill| {
            fill.user == data_type.identifier().unwrap_or_default()
                && fill.twap_id > 0
                && custom.data_type == *data_type
        })
}

async fn wait_for_all_dex_asset_ctxs_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };

                custom
                    .data
                    .as_any()
                    .downcast_ref::<HyperliquidAllDexsAssetCtxs>()
                    .is_some_and(|payload| {
                        payload.entries.iter().any(|entry| {
                            entry.instrument_id == InstrumentId::from("BTC-USD-PERP.HYPERLIQUID")
                                && entry.mark_price.to_string() == "77562.0"
                        }) && payload.entries.iter().any(|entry| {
                            entry.instrument_id
                                == InstrumentId::from("xyz:TSLA-USD-PERP.HYPERLIQUID")
                                && entry.dex == "xyz"
                        })
                    })
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_disconnect() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let config = create_data_client_config(addr);
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config))
        .unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("hyperliquid-data-streams");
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
}

#[rstest]
#[case::configured_timeout(Some(2), Some(2))]
#[case::default_timeout(None, Some(30))]
#[case::released(Some(2), None)]
#[tokio::test(start_paused = true)]
async fn test_data_client_websocket_handshake(
    #[case] timeout_secs: Option<u64>,
    #[case] expected_timeout_secs: Option<u64>,
) {
    let handshake_seen = Arc::new(tokio::sync::Notify::new());
    let handshake_release = Arc::new(tokio::sync::Notify::new());

    let router = create_test_router(TestServerState::default()).route(
        "/held-ws",
        axum::routing::get({
            let handshake_seen = handshake_seen.clone();
            let handshake_release = handshake_release.clone();
            move |ws: WebSocketUpgrade| async move {
                handshake_seen.notify_one();
                handshake_release.notified().await;
                ws.on_upgrade(|socket| handle_ws_socket(socket, TestServerState::default()))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut server = tokio::task::JoinSet::new();
    server.spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.base_url_ws = Some(format!("ws://{addr}/held-ws"));
    if let Some(timeout_secs) = timeout_secs {
        config.ws_timeout_secs = timeout_secs;
    }

    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config))
        .unwrap();

    {
        let mut connect = std::pin::pin!(client.connect());
        with_clock_hold("Hyperliquid WebSocket upgrade request", async {
            tokio::select! {
                () = handshake_seen.notified() => {}
                result = &mut connect => panic!("connection finished before the upgrade: {result:?}"),
            }
        })
        .await;

        if let Some(seconds) = expected_timeout_secs {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            let error = tokio::time::timeout(Duration::from_secs(1), connect)
                .await
                .expect("transport handshake deadline did not fire")
                .unwrap_err();

            let Some(TransportError::Io(cause)) = error.downcast_ref::<TransportError>() else {
                panic!("expected a transport I/O timeout: {error:#}");
            };

            assert_eq!(cause.kind(), std::io::ErrorKind::TimedOut);
            assert_eq!(
                cause.to_string(),
                format!("connection timed out after {seconds}s")
            );
        } else {
            handshake_release.notify_one();
            with_clock_hold("Hyperliquid data startup after upgrade", connect)
                .await
                .unwrap();
        }
    }

    tokio::time::resume();

    let connected = expected_timeout_secs.is_none();
    let endpoint = Ustr::from("hyperliquid-data-streams");
    assert_eq!(client.is_connected(), connected);
    assert_eq!(
        registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).is_some(),
        connected
    );

    if !connected {
        assert!(client.session_tasks.is_empty());
        assert!(client.pending_tasks.is_empty());
    }

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*HYPERLIQUID_CLIENT_ID, endpoint).is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn test_data_client_rejects_zero_websocket_handshake_timeout() {
    let addr = start_mock_server(TestServerState::default()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.ws_timeout_secs = 0;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    let error = client.connect().await.unwrap_err();

    let Some(TransportError::Io(cause)) = error.downcast_ref::<TransportError>() else {
        panic!("expected the transport to reject the timeout: {error:#}");
    };

    assert_eq!(cause.kind(), std::io::ErrorKind::InvalidInput);
    assert!(cause.to_string().contains("connect_timeout_ms"));
    assert!(!client.is_connected());
}

#[rstest]
#[case::healthy(false)]
#[case::after_metadata_outage(true)]
#[tokio::test]
async fn test_data_client_emits_instruments_on_connect(#[case] initial_outage: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();

    if initial_outage {
        *state.reject_info_requests.lock().await = true;
        let error = client.connect().await.unwrap_err();
        assert!(format!("{error:#}").contains("no usable metadata"));
        assert!(!client.is_connected());
        *state.reject_info_requests.lock().await = false;
    }

    client.connect().await.unwrap();

    let mut instrument_count = 0;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Instrument(_))) {
            instrument_count += 1;
        }
    }

    assert_eq!(instrument_count, 7);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_hip3_instruments() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let mut standard_perp_symbols = Vec::new();
    let mut hip3_symbols = Vec::new();
    let mut hip3_settlements = Vec::new();
    let mut spot_symbols = Vec::new();

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            let symbol = instrument.id().symbol.to_string();
            if symbol.contains(':') {
                hip3_settlements.push((
                    symbol.clone(),
                    instrument.settlement_currency().code.to_string(),
                ));
                hip3_symbols.push(symbol);
            } else if symbol.ends_with("-SPOT") {
                spot_symbols.push(symbol);
            } else {
                standard_perp_symbols.push(symbol);
            }
        }
    }

    // Mock returns 3 standard perps (BTC, ETH, ATOM), 3 HIP-3 (xyz:XYZ100, xyz:TSLA, xyz:NVDA),
    // and 1 spot (PURR-USDC-SPOT).
    assert_eq!(standard_perp_symbols.len(), 3);
    assert_eq!(hip3_symbols.len(), 3);
    assert_eq!(spot_symbols.len(), 1);
    assert!(
        hip3_symbols
            .iter()
            .any(|i: &String| i == "xyz:XYZ100-USD-PERP")
    );
    assert!(
        hip3_symbols
            .iter()
            .any(|i: &String| i == "xyz:TSLA-USD-PERP")
    );
    assert!(
        hip3_symbols
            .iter()
            .any(|i: &String| i == "xyz:NVDA-USD-PERP")
    );
    assert!(hip3_settlements.contains(&("xyz:TSLA-USD-PERP".to_string(), "USDH".to_string(),)));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::unfiltered(
    json!({}),
    &[
        "1-NO-OUTCOME", "1-YES-OUTCOME", "2-NO-OUTCOME", "2-YES-OUTCOME",
        "3-NO-OUTCOME", "3-YES-OUTCOME", "ATOM-USD-PERP", "BTC-USD-PERP",
        "ETH-USD-PERP", "PURR-USDC-SPOT", "xyz:NVDA-USD-PERP", "xyz:TSLA-USD-PERP",
        "xyz:XYZ100-USD-PERP",
    ],
)]
#[case::perp(json!({"market_types": "PeRp"}), &["ATOM-USD-PERP", "BTC-USD-PERP", "ETH-USD-PERP"])]
#[case::hip3(
    json!({"market_types": ["perp_hip3"]}),
    &["xyz:NVDA-USD-PERP", "xyz:TSLA-USD-PERP", "xyz:XYZ100-USD-PERP"],
)]
#[case::spot_alias(json!({"kinds": "spot"}), &["PURR-USDC-SPOT"])]
#[case::outcome(
    json!({"market_types": ["outcome"]}),
    &["1-NO-OUTCOME", "1-YES-OUTCOME", "2-NO-OUTCOME", "2-YES-OUTCOME", "3-NO-OUTCOME", "3-YES-OUTCOME"],
)]
#[case::base(json!({"bases": ["btc", "purr"]}), &["BTC-USD-PERP", "PURR-USDC-SPOT"])]
#[case::quote(
    json!({"quotes": "usdh"}),
    &["2-NO-OUTCOME", "2-YES-OUTCOME", "xyz:NVDA-USD-PERP", "xyz:TSLA-USD-PERP", "xyz:XYZ100-USD-PERP"],
)]
#[case::symbol(json!({"symbols": "XYZ:TSLA-USD-PERP"}), &["xyz:TSLA-USD-PERP"])]
#[case::intersection(
    json!({"market_types": ["perp", "spot"], "kinds": "outcome", "bases": "btc"}),
    &["BTC-USD-PERP"],
)]
#[case::empty_primary(json!({"market_types": [], "kinds": "spot"}), &["PURR-USDC-SPOT"])]
#[case::no_match(json!({"symbols": "ABSENT-USD-PERP"}), &[])]
#[tokio::test]
async fn test_data_client_filters_loaded_instruments(
    #[case] filters: Value,
    #[case] expected: &[&str],
) {
    let state = TestServerState {
        serve_outcome_meta: true,
        ..Default::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.instrument_provider.filters = serde_json::from_value(filters).unwrap();
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let mut symbols = Vec::new();

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            symbols.push(instrument.symbol());
        }
    }

    symbols.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));

    assert_eq!(
        symbols
            .iter()
            .map(|symbol| symbol.as_str())
            .collect::<Vec<_>>(),
        expected,
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::refresh(None)]
#[case::dated(Some(Timestamp::UNIX_EPOCH))]
#[tokio::test]
async fn test_data_client_request_preserves_instrument_filters(#[case] start: Option<Timestamp>) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config
        .instrument_provider
        .filters
        .insert("bases".into(), json!("btc"));
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    *state.new_perp_listed.lock().await = true;

    let mut request = instruments_request();
    request.start = start;
    let request_id = request.request_id;
    client.request_instruments(request).unwrap();
    let events = recv_until_response(&mut rx).await;
    let (response, published) = events.split_last().unwrap();

    let DataEvent::Response(DataResponse::Instruments(response)) = response else {
        panic!("Expected instrument response, was {response:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.start, start.map(|_| UnixNanos::default()));
    assert_eq!(response.data.len(), 1);
    assert_eq!(
        response.data[0].id(),
        InstrumentId::from("BTC-USD-PERP.HYPERLIQUID")
    );
    assert!(
        !published
            .iter()
            .any(|event| matches!(event, DataEvent::Data(Data::Instrument(_))))
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::scalar(json!(42))]
#[case::array_member(json!(["BTC-USD-PERP", 42]))]
fn test_data_client_rejects_invalid_instrument_filter(#[case] value: Value) {
    let mut config = HyperliquidDataClientConfig::default();
    config
        .instrument_provider
        .filters
        .insert("symbols".into(), value);

    let error = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap_err();

    assert_eq!(
        error.downcast_ref::<ConfigError>(),
        Some(&ConfigError::invalid_format(
            "instrument_provider.filters.symbols",
            "a string or an array of strings",
        )),
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_trades() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    // Drain instrument events from connect
    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let cmd = SubscribeTrades::new(
        instrument_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_trades(cmd).unwrap();

    // Drain until we get a trade (subscription is async via get_runtime)
    wait_until_async(
        || {
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::Trade(_))) => break true,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_quotes() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_quotes(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for quote event")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Data(Data::Quote(_))),
        "Expected Quote event, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_bar_commands_report_only_accepted_members() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let bar_type = BarType::from("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL");
    let invalid_bar_type = BarType::from("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-MID-EXTERNAL");
    let bar_types = [invalid_bar_type, bar_type];
    let candles = [json!({"type": "candle", "coin": "BTC", "interval": "1m"})];

    let subscribe = SubscribeBars::new(
        bar_types,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let subscribe_error = client.subscribe_bars(subscribe).unwrap_err();
    wait_until_async(
        || async { *state.subscriptions.lock().await == candles },
        Duration::from_secs(5),
    )
    .await;

    let unsubscribe = UnsubscribeBars::new(
        bar_types,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let unsubscribe_error = client.unsubscribe_bars(&unsubscribe).unwrap_err();
    wait_until_async(
        || async { *state.unsubscriptions.lock().await == candles },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    for error in [subscribe_error, unsubscribe_error] {
        let partial = error.downcast_ref::<SubscriptionError>().unwrap();
        assert_eq!(partial.bar_types_accepted, [bar_type]);
        assert!(partial.instrument_ids_accepted.is_empty());
        assert_eq!(
            partial.source.to_string(),
            "Hyperliquid candles do not support MID bars"
        );
    }

    assert_eq!(*state.subscriptions.lock().await, candles);
    assert_eq!(*state.unsubscriptions.lock().await, candles);
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_custom_open_interest() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let data_type = open_interest_data_type(instrument_id);
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.unsubscriptions.lock().await.is_empty()
                    && state.subscriptions.lock().await.iter().any(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_for_open_interest_event(&mut rx, instrument_id, data_type.clone()).await;

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_shared_asset_context_subscription_with_open_interest() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
                    .count()
                    == 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let data_type = open_interest_data_type(instrument_id);
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
                    .count()
                    == 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_for_open_interest_event_after_asset_context_update(
        &state,
        &mut rx,
        instrument_id,
        data_type.clone(),
    )
    .await;

    let active_asset_ctx_subscriptions = state
        .subscriptions
        .lock()
        .await
        .iter()
        .filter(|subscription| {
            subscription.get("type").and_then(|value| value.as_str()) == Some("activeAssetCtx")
        })
        .count();
    assert_eq!(active_asset_ctx_subscriptions, 1);

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
                    .count()
                    == 0
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .unsubscribe_mark_prices(&UnsubscribeMarkPrices::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
                    .count()
                    == 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_resubscribe_custom_open_interest_emits_initial_value_again() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let data_type = open_interest_data_type(instrument_id);

    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_for_open_interest_event(&mut rx, instrument_id, data_type.clone()).await;

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("activeAssetCtx")
                    })
                    .count()
                    == 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_for_open_interest_event(&mut rx, instrument_id, data_type).await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_twap_history_requires_user_metadata() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let data_type = DataType::new("HyperliquidTwapHistory", None, None);
    let err = client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect_err("missing user metadata must fail");

    assert!(
        err.to_string()
            .contains("HyperliquidTwapHistory subscriptions require metadata['user']"),
        "unexpected error: {err}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_twap_history_rejects_non_canonical_user_metadata() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let user = twap_fixture_user("ws_user_twap_history.json");
    let data_type = twap_history_data_type(&format!(" {user} "));
    let err = client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect_err("non-canonical user metadata must fail");

    assert_eq!(
        err.to_string(),
        "metadata['user'] must not contain surrounding whitespace",
    );
    assert!(state.subscriptions.lock().await.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_unsubscribe_twap_history() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let user = twap_fixture_user("ws_user_twap_history.json");
    let data_type = twap_history_data_type(&user);
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            let user = user.clone();
            async move {
                state.subscriptions.lock().await.iter().any(|subscription| {
                    subscription.get("type").and_then(|value| value.as_str())
                        == Some("userTwapHistory")
                        && subscription.get("user").and_then(|value| value.as_str())
                            == Some(user.as_str())
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_for_twap_history_event(&mut rx, data_type.clone()).await;

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("userTwapHistory")
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_unsubscribe_twap_slice_fills() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let user = twap_fixture_user("ws_user_twap_slice_fills.json");
    let data_type = twap_slice_fill_data_type(&user);
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            let user = user.clone();
            async move {
                state.subscriptions.lock().await.iter().any(|subscription| {
                    subscription.get("type").and_then(|value| value.as_str())
                        == Some("userTwapSliceFills")
                        && subscription.get("user").and_then(|value| value.as_str())
                            == Some(user.as_str())
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_for_twap_slice_fill_event(&mut rx, data_type.clone()).await;

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("userTwapSliceFills")
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::empty(json!({"dex": ""}), None, "metadata['dex'] must not be empty, omit it for the default feed")]
#[case::whitespace_only(json!({"dex": " \t"}), None, "metadata['dex'] must not contain surrounding whitespace")]
#[case::leading_whitespace(json!({"dex": " xyz"}), None, "metadata['dex'] must not contain surrounding whitespace")]
#[case::trailing_whitespace(json!({"dex": "xyz\n"}), None, "metadata['dex'] must not contain surrounding whitespace")]
#[case::number(json!({"dex": 1}), None, "metadata['dex'] must be a string")]
#[case::null(json!({"dex": null}), None, "metadata['dex'] must be a string")]
#[case::list(json!({"dex": ["xyz"]}), None, "metadata['dex'] must be a string")]
#[case::other_key(json!({"user": "xyz"}), None, "HyperliquidAllMids supports only metadata['dex'] and no identifier")]
#[case::dex_and_other_key(json!({"dex": "xyz", "user": "a"}), None, "HyperliquidAllMids supports only metadata['dex'] and no identifier")]
#[case::identifier(json!({}), Some("xyz"), "HyperliquidAllMids supports only metadata['dex'] and no identifier")]
#[case::dex_and_identifier(json!({"dex": "xyz"}), Some("xyz"), "HyperliquidAllMids supports only metadata['dex'] and no identifier")]
#[tokio::test]
async fn test_data_client_refuses_undeliverable_all_mids_data_type(
    #[case] metadata: Value,
    #[case] identifier: Option<&str>,
    #[case] expected: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let refused = all_mids_data_type(Some(metadata), identifier);
    let subscribed = client.subscribe(custom_data_subscription(refused.clone()));
    let unsubscribed = client.unsubscribe(&custom_data_unsubscription(refused));

    // Each command runs in its own task, so wait for one before sending the next
    let sent_later = twap_history_data_type("0xabc");
    let has_sent_later = |sent: &[Value]| sent.iter().any(|sent| sent["type"] == "userTwapHistory");
    client
        .subscribe(custom_data_subscription(sent_later.clone()))
        .unwrap();
    wait_until_async(
        || async { has_sent_later(&state.subscriptions.lock().await) },
        Duration::from_secs(5),
    )
    .await;
    client
        .unsubscribe(&custom_data_unsubscription(sent_later))
        .unwrap();
    wait_until_async(
        || async { has_sent_later(&state.unsubscriptions.lock().await) },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();

    let sent = [json!({"type": "userTwapHistory", "user": "0xabc"})];
    assert_eq!(*state.subscriptions.lock().await, sent);
    assert_eq!(*state.unsubscriptions.lock().await, sent);
    assert_eq!(subscribed.unwrap_err().to_string(), expected);
    assert_eq!(unsubscribed.unwrap_err().to_string(), expected);
}

#[rstest]
#[tokio::test]
async fn test_data_client_all_mids_empty_metadata_selects_default_feed() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let data_type = all_mids_data_type(Some(json!({})), None);
    client
        .subscribe(custom_data_subscription(data_type.clone()))
        .unwrap();
    let (delivered, _) = recv_all_mids(&mut rx).await;
    client
        .unsubscribe(&custom_data_unsubscription(data_type.clone()))
        .unwrap();
    wait_for_unsubscriptions(&state, 1).await;
    client.disconnect().await.unwrap();

    let sent = [json!({"type": "allMids"})];
    assert_eq!(delivered, data_type);
    assert_eq!(*state.subscriptions.lock().await, sent);
    assert_eq!(*state.unsubscriptions.lock().await, sent);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AllMidsOwner {
    Default,
    Builder,
    Refused,
}

#[rstest]
#[tokio::test]
async fn test_data_client_all_mids_feeds_survive_refused_data_type(
    #[values("", " xyz")] refused_dex: &str,
    #[values(
        [AllMidsOwner::Refused, AllMidsOwner::Default, AllMidsOwner::Builder],
        [AllMidsOwner::Default, AllMidsOwner::Builder, AllMidsOwner::Refused]
    )]
    subscribe_order: [AllMidsOwner; 3],
    #[values(
        [AllMidsOwner::Refused, AllMidsOwner::Default, AllMidsOwner::Builder],
        [AllMidsOwner::Refused, AllMidsOwner::Builder, AllMidsOwner::Default],
        [AllMidsOwner::Default, AllMidsOwner::Refused, AllMidsOwner::Builder],
        [AllMidsOwner::Default, AllMidsOwner::Builder, AllMidsOwner::Refused],
        [AllMidsOwner::Builder, AllMidsOwner::Refused, AllMidsOwner::Default],
        [AllMidsOwner::Builder, AllMidsOwner::Default, AllMidsOwner::Refused]
    )]
    release_order: [AllMidsOwner; 3],
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let data_type = |owner| match owner {
        AllMidsOwner::Default => all_mids_data_type(None, None),
        AllMidsOwner::Builder => all_mids_data_type(Some(json!({"dex": "xyz"})), None),
        AllMidsOwner::Refused => all_mids_data_type(Some(json!({"dex": refused_dex})), None),
    };

    let default_ids = ["BTC-USD-PERP", "ETH-USD-PERP", "PURR-USDC-SPOT"];

    let builder_ids = [
        "xyz:NVDA-USD-PERP",
        "xyz:TSLA-USD-PERP",
        "xyz:XYZ100-USD-PERP",
    ];

    let default_mids = (
        data_type(AllMidsOwner::Default),
        default_ids.map(all_mids_id),
    );

    let builder_mids = (
        data_type(AllMidsOwner::Builder),
        builder_ids.map(all_mids_id),
    );

    let default_sent = json!({"type": "allMids"});
    let builder_sent = json!({"type": "allMids", "dex": "xyz"});

    for owner in subscribe_order {
        let result = client.subscribe(custom_data_subscription(data_type(owner)));
        assert_eq!(result.is_err(), owner == AllMidsOwner::Refused);

        // Each command runs in its own task, so wait for one feed before opening the next
        match owner {
            AllMidsOwner::Default => assert_eq!(recv_all_mids(&mut rx).await, default_mids),
            AllMidsOwner::Builder => assert_eq!(recv_all_mids(&mut rx).await, builder_mids),
            AllMidsOwner::Refused => {}
        }
    }

    let refused = custom_data_unsubscription(data_type(AllMidsOwner::Refused));
    client.unsubscribe(&refused).unwrap_err();
    state.all_mids_updates.notify_one();
    assert_eq!(recv_all_mids(&mut rx).await, default_mids);
    assert_eq!(recv_all_mids(&mut rx).await, builder_mids);

    state.disconnects.notify_one();
    assert_eq!(recv_all_mids(&mut rx).await, default_mids);
    assert_eq!(recv_all_mids(&mut rx).await, builder_mids);

    let mut remaining = vec![AllMidsOwner::Default, AllMidsOwner::Builder];
    let mut released = Vec::new();

    for owner in release_order {
        let result = client.unsubscribe(&custom_data_unsubscription(data_type(owner)));
        assert_eq!(result.is_err(), owner == AllMidsOwner::Refused);
        remaining.retain(|remaining| *remaining != owner);

        match owner {
            AllMidsOwner::Default => released.push(default_sent.clone()),
            AllMidsOwner::Builder => released.push(builder_sent.clone()),
            AllMidsOwner::Refused => {}
        }

        wait_for_unsubscriptions(&state, released.len()).await;
        state.all_mids_updates.notify_one();

        for owner in &remaining {
            let expected = match owner {
                AllMidsOwner::Default => &default_mids,
                _ => &builder_mids,
            };

            assert_eq!(recv_all_mids(&mut rx).await, *expected);
        }
    }

    client.disconnect().await.unwrap();

    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, DataEvent::Data(Data::Custom(_))));
    }

    // The second pair is the replay after the reconnect
    assert_eq!(
        *state.subscriptions.lock().await,
        [
            default_sent.clone(),
            builder_sent.clone(),
            default_sent,
            builder_sent
        ]
    );
    assert_eq!(*state.unsubscriptions.lock().await, released);
}

fn all_mids_id(symbol: &str) -> InstrumentId {
    InstrumentId::from(format!("{symbol}.HYPERLIQUID").as_str())
}

async fn recv_all_mids(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> (DataType, [InstrumentId; 3]) {
    let custom = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let DataEvent::Data(Data::Custom(custom)) = rx.recv().await.unwrap() {
                break custom;
            }
        }
    })
    .await
    .expect("timed out waiting for all mids");

    let all_mids = custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidAllMids>()
        .unwrap();
    let mut ids = all_mids.mids.keys().copied().collect::<Vec<_>>();
    ids.sort_unstable();
    (custom.data_type.clone(), ids.try_into().unwrap())
}

async fn wait_for_unsubscriptions(state: &TestServerState, count: usize) {
    wait_until_async(
        || async { state.unsubscriptions.lock().await.len() >= count },
        Duration::from_secs(5),
    )
    .await;
}

#[derive(Debug)]
struct AllMidsActor {
    core: DataActorCore,
    data_types: Vec<DataType>,
    release_after: usize,
    received: Rc<RefCell<Vec<DataType>>>,
}

nautilus_actor!(AllMidsActor);

impl DataActor for AllMidsActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        for data_type in self.data_types.clone() {
            self.subscribe_data(data_type, Some(*HYPERLIQUID_CLIENT_ID), None);
        }

        Ok(())
    }

    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        self.received.borrow_mut().push(data.data_type.clone());

        if self.received.borrow().len() == self.release_after {
            for data_type in self.data_types.clone() {
                self.unsubscribe_data(data_type, Some(*HYPERLIQUID_CLIENT_ID), None);
            }
        }

        Ok(())
    }
}

async fn wait_for_received(received: &RefCell<Vec<DataType>>, count: usize) {
    wait_until_async(
        || async { received.borrow().len() >= count },
        Duration::from_secs(15),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_all_mids_feeds_close_with_last_valid_owner() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_name("HyperliquidAllMidsOwners")
        .with_reconciliation(false)
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(HyperliquidDataClientFactory::new()),
            Box::new(create_data_client_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();

    let default = all_mids_data_type(None, None);
    let builder = all_mids_data_type(Some(json!({"dex": "xyz"})), None);
    let refused = [json!(""), json!(" xyz"), json!(1)]
        .map(|dex| all_mids_data_type(Some(json!({"dex": dex})), None));
    let mut mixed = refused.to_vec();
    mixed.extend([default.clone(), builder.clone()]);

    // The first actor also holds the refused data types, and releases all of them early
    let received = [
        ("MIXED-001", mixed, 2),
        ("VALID-001", vec![default.clone(), builder.clone()], 6),
    ]
    .map(|(actor_id, data_types, release_after)| {
        let received = Rc::new(RefCell::new(Vec::new()));
        node.add_actor(AllMidsActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from(actor_id)),
                ..DataActorConfig::default()
            }),
            data_types,
            release_after,
            received: received.clone(),
        })
        .unwrap();

        received
    });

    let handle = node.handle();
    let last_owner = received[1].clone();
    let drive = async {
        wait_for_received(&last_owner, 2).await;
        state.all_mids_updates.notify_one();
        wait_for_received(&last_owner, 4).await;
        let early = state.unsubscriptions.lock().await.clone();
        state.disconnects.notify_one();
        wait_for_received(&last_owner, 6).await;
        wait_for_unsubscriptions(&state, 2).await;
        handle.stop();
        early
    };

    let (result, early) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(node.run(), drive)
    })
    .await
    .expect("feeds must close");

    result.unwrap();

    let sent = [
        json!({"type": "allMids"}),
        json!({"type": "allMids", "dex": "xyz"}),
    ];

    // Each actor opens and closes both feeds at once, and those commands can run in either order
    let sorted = |sent: &[Value]| {
        let mut sent = sent.to_vec();
        sent.sort_by_key(ToString::to_string);
        sent
    };

    for received in &received {
        received
            .borrow_mut()
            .sort_by_key(|data_type| data_type.topic().to_string());
    }

    let feeds = [default, builder];
    assert_eq!(*received[0].borrow(), feeds);
    assert_eq!(
        *received[1].borrow(),
        feeds.each_ref().map(|feed| vec![feed.clone(); 3]).concat()
    );
    assert_eq!(early, Vec::<Value>::new());
    assert_eq!(
        sorted(&state.subscriptions.lock().await),
        sorted(&[&sent[..], &sent].concat())
    );
    assert_eq!(sorted(&state.unsubscriptions.lock().await), sorted(&sent));
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_all_dex_asset_ctxs_custom_data() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let data_type = DataType::new("HyperliquidAllDexsAssetCtxs", None, None);
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.subscriptions.lock().await.iter().any(|subscription| {
                    subscription.get("type").and_then(|value| value.as_str())
                        == Some("allDexsAssetCtxs")
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_for_all_dex_asset_ctxs_event(&mut rx).await;

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("allDexsAssetCtxs")
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_filters_all_dex_asset_ctxs() {
    let _log_capture = lock_stale_log_capture().await;
    let logger = install_capturing_warn_logger();
    let addr = start_mock_server(TestServerState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config
        .instrument_provider
        .filters
        .insert("symbols".into(), json!("ETH-USD-PERP"));
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let data_type = DataType::new("HyperliquidAllDexsAssetCtxs", None, None);

    let subscription = SubscribeCustomData::new(
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe(subscription).unwrap();

    let custom = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if let DataEvent::Data(Data::Custom(custom)) = event
                && custom.data_type == data_type
            {
                return custom;
            }
        }

        panic!("Data event channel closed before emitting all-dex asset contexts");
    })
    .await
    .expect("Timed out waiting for all-dex asset contexts");

    let payload = custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidAllDexsAssetCtxs>()
        .unwrap();

    assert_eq!(payload.entries.len(), 1);
    assert_eq!(
        payload.entries[0].instrument_id,
        InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"),
    );
    assert_eq!(payload.entries[0].mark_price, Price::from("2123.7"));
    assert!(!logger.messages().iter().any(|message| {
        message == "Missing Hyperliquid allDexsAssetCtxs instrument mapping for dex='' index=0"
    }));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_removes_market_that_stops_matching_quotes() {
    let state = TestServerState::default();
    *state.hip3_collateral_token.lock().await = Some(0);
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config
        .instrument_provider
        .filters
        .insert("quotes".into(), json!("USDC"));
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("xyz:TSLA-USD-PERP.HYPERLIQUID");
    client
        .subscribe_instrument_status(instrument_status_subscription(instrument_id))
        .unwrap();
    let initial_status = rx.try_recv().unwrap();

    let DataEvent::Data(Data::InstrumentStatus(status)) = initial_status else {
        panic!("Expected initial trading status, was {initial_status:?}");
    };

    assert_eq!(status.instrument_id, instrument_id);
    assert_eq!(status.action, MarketStatusAction::Trading);

    *state.all_perp_metas_unavailable.lock().await = true;
    client.request_instruments(instruments_request()).unwrap();
    let partial = recv_until_response(&mut rx).await;
    assert!(instrument_statuses(&partial).is_empty());
    client
        .subscribe_instrument(SubscribeInstrument::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    let cached = rx.try_recv().unwrap();
    assert!(
        matches!(cached, DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == instrument_id)
    );

    *state.all_perp_metas_unavailable.lock().await = false;
    *state.hip3_collateral_token.lock().await = Some(360);
    client.request_instruments(instruments_request()).unwrap();
    let refreshed = recv_until_response(&mut rx).await;

    let Some(DataEvent::Response(DataResponse::Instruments(response))) = refreshed.last() else {
        panic!("Expected filtered instruments response");
    };

    assert_eq!(response.data.len(), 4);
    assert!(
        response
            .data
            .iter()
            .all(|instrument| !instrument.symbol().as_str().contains(':'))
    );
    assert!(instrument_statuses(&refreshed).is_empty());

    let command = SubscribeInstrument::new(
        instrument_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_instrument(command).unwrap();
    assert!(rx.try_recv().is_err());
    let data_type = DataType::new("HyperliquidAllDexsAssetCtxs", None, None);

    let subscription = SubscribeCustomData::new(
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe(subscription).unwrap();

    let ids = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if let DataEvent::Data(Data::Custom(custom)) = event
                && custom.data_type == data_type
            {
                let payload = custom
                    .data
                    .as_any()
                    .downcast_ref::<HyperliquidAllDexsAssetCtxs>()
                    .unwrap();
                return payload
                    .entries
                    .iter()
                    .map(|entry| entry.instrument_id)
                    .collect::<Vec<_>>();
            }
        }

        panic!("Data event channel closed before emitting all-dex asset contexts");
    })
    .await
    .unwrap();

    assert_eq!(
        ids,
        [
            "BTC-USD-PERP.HYPERLIQUID",
            "ETH-USD-PERP.HYPERLIQUID",
            "ATOM-USD-PERP.HYPERLIQUID"
        ]
        .map(InstrumentId::from)
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_partial_instrument_fetch_preserves_hip3_asset_ctxs_mapping() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    // the fetch now falls back to `meta`, which covers only the standard dex, and
    // rebuilds the allDexsAssetCtxs mapping from that partial result
    *state.all_perp_metas_unavailable.lock().await = true;

    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(*HYPERLIQUID_CLIENT_ID),
            Some(*HYPERLIQUID_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    recv_until_response(&mut rx).await;

    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            DataType::new("HyperliquidAllDexsAssetCtxs", None, None),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    // requires both a standard-dex entry and an `xyz` HIP-3 entry
    wait_for_all_dex_asset_ctxs_event(&mut rx).await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_concurrent_requests_publish_latest_definition_last() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    // the first request fetches the original BTC definition and is held there
    *state.hold_next_all_perp_metas.lock().await = true;
    client.request_instrument(btc_instrument_request()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.all_perp_metas_held.notified())
        .await
        .expect("timeout waiting for the first request to reach allPerpMetas");

    // the venue then changes BTC and a second request fetches the new definition
    *state.btc_size_decimals_changed.lock().await = true;
    client.request_instrument(btc_instrument_request()).unwrap();

    // give the second request time to finish first if nothing serializes the passes
    let mut events = Vec::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        recv_until_responses(&mut rx, &mut events, 1),
    )
    .await;

    state.all_perp_metas_release.notify_one();
    recv_until_responses(&mut rx, &mut events, 2).await;

    let btc = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let last_btc_definition = events
        .iter()
        .rev()
        .find_map(|event| match event {
            DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == btc => {
                Some(instrument)
            }
            _ => None,
        })
        .expect("changed BTC definition was never published");

    // an older fetch applied last would republish the original size precision of 5
    assert_eq!(last_btc_definition.size_precision(), 4);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_book_deltas() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for book deltas event")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Data(Data::BookDeltas(_))),
        "Expected Deltas event, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::perp("BTC-USD-PERP.HYPERLIQUID", "BTC")]
#[case::spot("PURR-USDC-SPOT.HYPERLIQUID", "PURR/USDC")]
#[case::hip3("xyz:NVDA-USD-PERP.HYPERLIQUID", "xyz:NVDA")]
#[tokio::test]
async fn compact_l2_reconstructs_snapshots_through_the_data_client(
    #[case] instrument_id: &str,
    #[case] coin: &str,
) {
    use nautilus_model::{
        orderbook::book::OrderBook,
        types::{Price, Quantity},
    };

    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from(instrument_id);
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();

    let initial = recv_compact_snapshot(&mut rx, instrument_id).await;
    assert_eq!(initial.deltas.len(), 41);
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    book.apply_deltas(&initial).unwrap();
    assert_eq!(book.best_ask_price(), Some(Price::from("101")));

    // Same timestamp: match the web reducer instead of deduplicating by time
    let update = compact_update(
        coin,
        1_703_875_200_000,
        &json!([[0, 2], [0]]),
        &json!([
            [{"p":"100","s":"2"},{"p":"80","s":"4"}],
            [{"p":"121","s":"3"}],
        ]),
    );
    state.compact_messages.lock().await.push(update);
    state.compact_updates.notify_one();
    let updated = recv_compact_snapshot(&mut rx, instrument_id).await;
    assert_eq!(updated.deltas.len(), 41);
    assert!(RecordFlag::F_SNAPSHOT.matches(updated.flags));
    assert!(RecordFlag::F_LAST.matches(updated.flags));
    assert_eq!(updated.deltas[0].action, BookAction::Clear);
    book.apply_deltas(&updated).unwrap();
    assert_eq!(book.best_bid_price(), Some(Price::from("100")));
    assert_eq!(book.best_bid_size(), Some(Quantity::from("2")));
    assert_eq!(book.best_ask_price(), Some(Price::from("102")));

    // Preserve every observation for capture, including unchanged books at equal timestamps
    state
        .compact_messages
        .lock()
        .await
        .extend(["3", "4", "4"].map(|size| {
            compact_update(
                coin,
                1_703_875_200_000,
                &json!([[], []]),
                &json!([[{"p":"100","s":size}], []]),
            )
        }));
    state.compact_updates.notify_one();

    for size in ["3", "4", "4"] {
        let observation = recv_compact_snapshot(&mut rx, instrument_id).await;
        assert_eq!(observation.ts_event, initial.ts_event);
        assert_eq!(observation.deltas.len(), 41);
        assert!(RecordFlag::F_SNAPSHOT.matches(observation.flags));
        assert!(RecordFlag::F_LAST.matches(observation.flags));
        book.apply_deltas(&observation).unwrap();
        assert_eq!(book.best_bid_size(), Some(Quantity::from(size)));
    }

    state
        .compact_messages
        .lock()
        .await
        .push(compact_snapshot(coin));
    state.compact_updates.notify_one();
    let replaced = recv_compact_snapshot(&mut rx, instrument_id).await;
    book.apply_deltas(&replaced).unwrap();
    assert_eq!(book.best_bid_size(), Some(Quantity::from("1")));
    assert_eq!(book.best_ask_price(), Some(Price::from("101")));

    let subscriptions = state.subscriptions.lock().await;
    let compact = subscriptions
        .iter()
        .find(|sub| sub["type"] == "l2")
        .unwrap();
    assert_eq!(compact["c"], coin);
    assert!(!subscriptions.iter().any(|sub| sub["type"] == "l2Book"));
    drop(subscriptions);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn compact_l2_keeps_multiple_instrument_baselines_independent() {
    use nautilus_model::{orderbook::book::OrderBook, types::Price};

    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let btc = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let hip3 = InstrumentId::from("xyz:NVDA-USD-PERP.HYPERLIQUID");
    for id in [btc, hip3] {
        client
            .subscribe_book_deltas(book_deltas_subscription(id))
            .unwrap();
        recv_compact_snapshot(&mut rx, id).await;
    }

    state.compact_messages.lock().await.extend([
        compact_update(
            "BTC",
            1_703_875_200_100,
            &json!([[], [0]]),
            &json!([[], []]),
        ),
        compact_update(
            "xyz:NVDA",
            1_703_875_200_100,
            &json!([[], [0, 1]]),
            &json!([[], []]),
        ),
    ]);
    state.compact_updates.notify_one();
    let btc_update = recv_compact_snapshot(&mut rx, btc).await;
    let hip3_update = recv_compact_snapshot(&mut rx, hip3).await;
    let mut btc_book = OrderBook::new(btc, BookType::L2_MBP);
    let mut hip3_book = OrderBook::new(hip3, BookType::L2_MBP);
    btc_book.apply_deltas(&btc_update).unwrap();
    hip3_book.apply_deltas(&hip3_update).unwrap();
    assert_eq!(btc_book.best_ask_price(), Some(Price::from("102")));
    assert_eq!(hip3_book.best_ask_price(), Some(Price::from("103")));
    let subscriptions = state.subscriptions.lock().await;
    assert_eq!(
        subscriptions
            .iter()
            .filter(|sub| sub["type"] == "l2")
            .count(),
        2
    );
    drop(subscriptions);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::deltas(false)]
#[case::depth_only(true)]
#[tokio::test]
async fn compact_l2_invalid_index_recovers_with_the_same_feed_and_precision(
    #[case] depth_only: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let params = Params::new(
        [
            ("n_sig_figs".to_owned(), json!(5)),
            ("mantissa".to_owned(), json!(2)),
        ]
        .into(),
    );

    if depth_only {
        let mut subscription = book_depth_subscription(id);
        subscription.params = Some(params);
        client.subscribe_book_depth(subscription).unwrap();
        recv_compact_depth_only(&mut rx, id).await;
    } else {
        let mut subscription = book_deltas_subscription(id);
        subscription.params = Some(params);
        client.subscribe_book_deltas(subscription).unwrap();
        recv_compact_snapshot(&mut rx, id).await;
    }
    state.compact_messages.lock().await.push(compact_update(
        "BTC",
        1_703_875_200_100,
        &json!([[20], []]),
        &json!([[], []]),
    ));
    state.compact_updates.notify_one();

    if depth_only {
        let recovered = recv_compact_depth_only(&mut rx, id).await;
        assert_eq!(recovered.asks[0].price, Price::from("101"));
    } else {
        let recovered = recv_compact_snapshot(&mut rx, id).await;
        assert_eq!(recovered.deltas.len(), 41);
    }
    let subscriptions = state.subscriptions.lock().await;
    assert_eq!(
        subscriptions
            .iter()
            .filter(|sub| sub["type"] == "l2")
            .count(),
        2
    );

    for subscription in subscriptions.iter().filter(|sub| sub["type"] == "l2") {
        assert_eq!(subscription["s"], 5);
        assert_eq!(subscription["m"], 2);
    }
    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(
        unsubscriptions.last().unwrap(),
        subscriptions
            .iter()
            .find(|sub| sub["type"] == "l2")
            .unwrap()
    );
    drop(unsubscriptions);
    drop(subscriptions);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::transport(false)]
#[case::malformed_compression(true)]
#[tokio::test]
async fn compact_l2_reconnect_replays_the_source_and_precision(#[case] malformed: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let mut subscription = book_deltas_subscription(id);
    subscription.params = Some(Params::new(
        [
            ("n_sig_figs".to_owned(), json!(5)),
            ("mantissa".to_owned(), json!(2)),
        ]
        .into(),
    ));
    client.subscribe_book_deltas(subscription).unwrap();
    recv_compact_snapshot(&mut rx, id).await;

    if malformed {
        state
            .compact_messages
            .lock()
            .await
            .push(json!({"channel":"l2","data":{"c":"!"}}));
        state.compact_updates.notify_one();
    } else {
        assert!(client.ws_client.request_reconnect());
    }

    let recovered = recv_compact_snapshot(&mut rx, id).await;
    assert_eq!(recovered.deltas.len(), 41);
    let subscriptions = state.subscriptions.lock().await;
    let books: Vec<_> = subscriptions
        .iter()
        .filter(|sub| sub["type"] == "l2")
        .collect();
    assert_eq!(books.len(), 2);
    assert_eq!(books[0], books[1]);
    assert_eq!(books[1]["s"], 5);
    assert_eq!(books[1]["m"], 2);
    drop(subscriptions);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn compact_l2_late_replay_snapshot_keeps_publishing() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = HyperliquidBookFeed::L2;
    config.stale_stream_recovery_enabled = false;
    config.book_snapshot_timeout_secs = 60;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(id))
        .unwrap();
    recv_compact_snapshot(&mut rx, id).await;

    *state.withhold_next_l2_book.lock().await = true;
    assert!(client.ws_client.request_reconnect());
    wait_for_frames(&state.subscriptions, "l2", "BTC", 2).await;

    let timeout = Duration::from_secs(60);
    let mut expired = Vec::new();
    wait_until_async(
        || {
            expired = client
                .book_sync
                .claim_expired_recoveries(Instant::now() + timeout);
            let observed = !expired.is_empty();
            async move { observed }
        },
        Duration::from_secs(5),
    )
    .await;

    let [(signal, recovery)] = expired.try_into().unwrap();
    assert_eq!(signal.instrument_id, id);
    state
        .compact_messages
        .lock()
        .await
        .push(compact_replacement_snapshot());
    state.compact_updates.notify_one();
    let replay = recv_compact_snapshot(&mut rx, id).await;

    let tasks = spawn_claimed_recovery(id, recovery, client.ws_client.clone(), timeout);
    wait_until_async(|| async { tasks.all_finished() }, Duration::from_secs(5)).await;

    state.compact_messages.lock().await.push(compact_update(
        "BTC",
        1_703_875_201_100,
        &json!([[], []]),
        &json!([[{"p":"100","s":"9"}], []]),
    ));
    state.compact_updates.notify_one();
    let update = recv_compact_snapshot(&mut rx, id).await;

    assert_snapshot(&replay, id, 41);
    assert_eq!(replay.ts_event.as_u64(), 1_703_875_201_000_000_000);
    assert_snapshot(&update, id, 41);
    assert_eq!(update.ts_event.as_u64(), 1_703_875_201_100_000_000);
    assert_eq!(update.deltas[1].order.size, Quantity::from("9"));
    assert_eq!(
        frames_for(&state.subscriptions, "BTC").await,
        vec![json!({"type":"l2","c":"BTC"}); 2],
    );
    assert!(frames_for(&state.unsubscriptions, "BTC").await.is_empty());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::initial(false)]
#[case::replay(true)]
#[tokio::test]
async fn compact_l2_recovers_missing_snapshot_without_stale_recovery(#[case] replay: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = HyperliquidBookFeed::L2;
    config.stale_stream_recovery_enabled = false;
    config.book_snapshot_timeout_secs = 1;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let mut subscription = book_deltas_subscription(id);
    subscription.params = Some(Params::new(
        [
            ("n_sig_figs".to_owned(), json!(5)),
            ("mantissa".to_owned(), json!(2)),
        ]
        .into(),
    ));

    if !replay {
        *state.withhold_next_l2_book.lock().await = true;
        *state.next_compact_snapshot.lock().await = Some(compact_replacement_snapshot());
    }

    client.subscribe_book_deltas(subscription).unwrap();

    if replay {
        recv_compact_snapshot(&mut rx, id).await;
        *state.withhold_next_l2_book.lock().await = true;
        *state.next_compact_snapshot.lock().await = Some(compact_replacement_snapshot());
        assert!(client.ws_client.request_reconnect());
    }

    let recovered = recv_compact_snapshot(&mut rx, id).await;
    let book_subscription = json!({"type":"l2","c":"BTC","s":5,"m":2});

    assert_snapshot(&recovered, id, 41);
    assert_eq!(recovered.ts_event.as_u64(), 1_703_875_201_000_000_000);
    assert_eq!(recovered.deltas[1].order.size, Quantity::from("7"));
    assert_eq!(
        frames_for(&state.subscriptions, "BTC").await,
        vec![book_subscription.clone(); 2 + usize::from(replay)],
    );
    assert_eq!(
        frames_for(&state.unsubscriptions, "BTC").await,
        vec![book_subscription],
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::synchronized(true)]
#[case::awaiting_snapshot(false)]
#[tokio::test]
async fn compact_l2_deltas_join_depth_at_a_fresh_snapshot(#[case] synchronized: bool) {
    let state = TestServerState::default();
    *state.withhold_l2_book.lock().await = !synchronized;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = HyperliquidBookFeed::L2;
    config.stale_stream_recovery_enabled = false;
    config.book_snapshot_timeout_secs = 0;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_depth(book_depth_subscription(id))
        .unwrap();

    if synchronized {
        recv_compact_depth_only(&mut rx, id).await;
        *state.withhold_l2_book.lock().await = true;
    }

    client
        .subscribe_book_deltas(book_deltas_subscription(id))
        .unwrap();

    let expected_subscriptions = 1 + usize::from(synchronized);
    wait_for_frames(&state.subscriptions, "l2", "BTC", expected_subscriptions).await;
    wait_until_async(
        || async { client.pending_tasks.all_finished() },
        Duration::from_secs(5),
    )
    .await;
    state
        .compact_messages
        .lock()
        .await
        .push(compact_replacement_snapshot());
    state.compact_updates.notify_one();

    let deltas = recv_compact_snapshot(&mut rx, id).await;
    let depth = recv_compact_depth_only(&mut rx, id).await;
    let book_subscription = json!({"type":"l2","c":"BTC"});

    assert_snapshot(&deltas, id, 41);
    assert_eq!(deltas.ts_event.as_u64(), 1_703_875_201_000_000_000);
    assert_eq!(depth.ts_event, deltas.ts_event);
    assert_eq!(depth.bids[0].size, Quantity::from("7"));
    assert_eq!(depth.asks[0].size, Quantity::from("3"));

    let level = |order: &BookOrder| (order.side, order.price, order.size);

    for (index, (bid, ask)) in depth.bids.iter().zip(&depth.asks).enumerate() {
        assert_eq!(level(bid), level(&deltas.deltas[1 + index].order));
        assert_eq!(level(ask), level(&deltas.deltas[21 + index].order));
    }

    assert_eq!(
        frames_for(&state.subscriptions, "BTC").await,
        vec![book_subscription.clone(); expected_subscriptions],
    );
    assert_eq!(
        frames_for(&state.unsubscriptions, "BTC").await,
        vec![book_subscription; usize::from(synchronized)],
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn compact_l2_depth_keeps_the_baseline_after_delta_unsubscribe() {
    use nautilus_common::messages::data::{SubscribeCommand, UnsubscribeCommand};

    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let deltas = book_deltas_subscription(id);
    client.subscribe_book_deltas(deltas.clone()).unwrap();
    recv_compact_snapshot(&mut rx, id).await;
    let depth = book_depth_subscription(id);
    client.subscribe_book_depth(depth.clone()).unwrap();
    wait_until_async(
        || {
            let complete = client.pending_tasks.all_finished();
            async move { complete }
        },
        Duration::from_secs(5),
    )
    .await;

    // A resubscribe gives a wire barrier after the depth registration command
    client.ws_client.resubscribe_book(id).await.unwrap();
    recv_compact_snapshot(&mut rx, id).await;
    let unsubscription = SubscribeCommand::BookDeltas(deltas).into_unsubscribe(
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let UnsubscribeCommand::BookDeltas(unsubscription) = unsubscription else {
        unreachable!()
    };
    client.unsubscribe_book_deltas(&unsubscription).unwrap();
    wait_until_async(
        || {
            let complete = client.pending_tasks.all_finished();
            async move { complete }
        },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(state.unsubscriptions.lock().await.len(), 1);

    state.compact_messages.lock().await.push(compact_update(
        "BTC",
        1_703_875_200_100,
        &json!([[], [0]]),
        &json!([[],[{"p":"121","s":"3"}]]),
    ));
    state.compact_updates.notify_one();
    let depth_event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::BookDepth(depth)) = rx.recv().await.unwrap()
                && depth.ts_event.as_u64() == 1_703_875_200_100_000_000
            {
                break depth;
            }
        }
    })
    .await
    .expect("depth lost its compact baseline after delta unsubscribe");
    assert_eq!(depth_event.asks[0].price, Price::from("102"));
    assert!(depth_event.ask_counts.iter().all(|count| *count == 0));

    let UnsubscribeCommand::BookDepth(unsubscription) = SubscribeCommand::BookDepth(depth)
        .into_unsubscribe(UUID4::new(), UnixNanos::default(), None)
    else {
        unreachable!()
    };
    client.unsubscribe_book_depth(&unsubscription).unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.unsubscriptions.lock().await.len() == 2 }
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(
        state
            .unsubscriptions
            .lock()
            .await
            .iter()
            .all(|sub| sub["type"] == "l2")
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::depth_remains(true)]
#[case::last_consumer(false)]
#[tokio::test]
async fn compact_l2_delta_unsubscribe_during_recovery(#[case] keep_depth: bool) {
    use nautilus_common::messages::data::{SubscribeCommand, UnsubscribeCommand};
    use nautilus_model::types::Quantity;

    use crate::websocket::client::tests::command_sender_lock;

    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    assert!(!config.stale_stream_recovery_enabled);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let mut deltas = book_deltas_subscription(id);
    deltas.params = Some(Params::new(
        [
            ("n_sig_figs".to_owned(), json!(5)),
            ("mantissa".to_owned(), json!(2)),
        ]
        .into(),
    ));
    client.subscribe_book_deltas(deltas.clone()).unwrap();
    recv_compact_snapshot(&mut rx, id).await;

    if keep_depth {
        client
            .subscribe_book_depth(book_depth_subscription(id))
            .unwrap();
        wait_until_async(
            || {
                let complete = client.pending_tasks.all_finished();
                async move { complete }
            },
            Duration::from_secs(5),
        )
        .await;

        // Establish that the retained consumer has received depth on the shared stream
        state.compact_messages.lock().await.push(compact_update(
            "BTC",
            1_703_875_200_100,
            &json!([[], []]),
            &json!([[], []]),
        ));
        state.compact_updates.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(DataEvent::Data(Data::BookDepth(depth))) = rx.recv().await {
                    assert_eq!(depth.bids[0].price, Price::from("100"));
                    break;
                }
            }
        })
        .await
        .expect("depth did not receive the baseline update");
    }

    let unsubscribe = SubscribeCommand::BookDeltas(deltas).into_unsubscribe(
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let UnsubscribeCommand::BookDeltas(unsubscribe) = unsubscribe else {
        unreachable!()
    };

    // Hold a read guard so the unsubscribe writer queues before recovery starts
    {
        let ws = client.ws_client.clone();
        let commands = command_sender_lock(&ws);
        let admission = commands.read().await;
        assert!(commands.try_read().is_ok());
        client.unsubscribe_book_deltas(&unsubscribe).unwrap();
        wait_until_async(
            || async { commands.try_read().is_err() },
            Duration::from_secs(5),
        )
        .await;

        state.compact_messages.lock().await.extend([
            compact_update(
                "BTC",
                1_703_875_200_160,
                &json!([[], []]),
                &json!([[{"p":"100","s":"2"}], []]),
            ),
            compact_update(
                "BTC",
                1_703_875_200_200,
                &json!([[20], []]),
                &json!([[], []]),
            ),
            bbo_message(),
        ]);
        state.compact_updates.notify_one();
        let depth_while_waiting = tokio::time::timeout(Duration::from_secs(5), async {
            let mut depth_seen = false;

            loop {
                match rx.recv().await.unwrap() {
                    DataEvent::Data(Data::Quote(_)) => return depth_seen,
                    DataEvent::Data(Data::BookDeltas(_)) => {
                        panic!("deltas emitted while the unsubscribe command was blocked");
                    }
                    DataEvent::Data(Data::BookDepth(depth)) => {
                        assert!(keep_depth);
                        assert_eq!(depth.ts_event.as_u64(), 1_703_875_200_160_000_000);
                        assert_eq!(depth.bids[0].size, Quantity::from("2"));
                        depth_seen = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("data client did not process the frame following the invalid update");
        assert_eq!(depth_while_waiting, keep_depth);
        assert_eq!(state.subscriptions.lock().await.len(), 1);
        assert!(state.unsubscriptions.lock().await.is_empty());
        drop(admission);
    }

    if keep_depth {
        let snapshot = recv_compact_depth_only(&mut rx, id).await;
        assert_eq!(snapshot.ts_event.as_u64(), 1_703_875_200_000_000_000);
        assert_eq!(snapshot.bids[0].size, Quantity::from("1"));

        state.compact_messages.lock().await.push(compact_update(
            "BTC",
            1_703_875_200_300,
            &json!([[], [0]]),
            &json!([[{"p":"100","s":"3"}], []]),
        ));
        state.compact_updates.notify_one();
        let depth = recv_compact_depth_only(&mut rx, id).await;
        assert_eq!(depth.ts_event.as_u64(), 1_703_875_200_300_000_000);
        assert_eq!(depth.bids[0].size, Quantity::from("3"));
        assert_eq!(depth.asks[0].price, Price::from("102"));
    } else {
        wait_until_async(
            || {
                let complete = client.pending_tasks.all_finished();
                async move { complete }
            },
            Duration::from_secs(5),
        )
        .await;

        // A quote subscription gives a wire barrier after all queued book commands
        client.ws_client.subscribe_quotes(id).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await.unwrap() {
                    DataEvent::Data(Data::Quote(_)) => break,
                    DataEvent::Data(Data::BookDeltas(_) | Data::BookDepth(_)) => {
                        panic!("book emitted after the final consumer left");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("quote wire barrier did not arrive");
    }

    let subscriptions = state.subscriptions.lock().await;
    let compact: Vec<_> = subscriptions
        .iter()
        .filter(|sub| sub["type"] == "l2")
        .collect();
    assert_eq!(compact.len(), if keep_depth { 2 } else { 1 });
    assert!(
        compact
            .iter()
            .all(|sub| **sub == json!({"type":"l2","c":"BTC","s":5,"m":2}))
    );
    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(unsubscriptions.as_slice(), std::slice::from_ref(compact[0]));
    drop(unsubscriptions);
    drop(subscriptions);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn compact_l2_queued_unsubscribe_retires_the_pending_publication() {
    use nautilus_common::messages::data::{SubscribeCommand, UnsubscribeCommand};

    use crate::websocket::client::tests::command_sender_lock;

    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.book_feed = crate::config::HyperliquidBookFeed::L2;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let mut deltas = book_deltas_subscription(id);
    let unsubscribe = SubscribeCommand::BookDeltas(deltas.clone()).into_unsubscribe(
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let UnsubscribeCommand::BookDeltas(unsubscribe) = unsubscribe else {
        unreachable!()
    };

    {
        let ws = client.ws_client.clone();
        let admission = command_sender_lock(&ws).read().await;
        client.subscribe_book_deltas(deltas.clone()).unwrap();
        client.unsubscribe_book_deltas(&unsubscribe).unwrap();
        deltas.params = Some(Params::new([("n_sig_figs".to_owned(), json!(5))].into()));
        client.subscribe_book_deltas(deltas).unwrap();
        drop(admission);
    }

    let snapshot = recv_compact_snapshot(&mut rx, id).await;
    assert_eq!(snapshot.instrument_id, id);
    assert_eq!(
        state.subscriptions.lock().await.as_slice(),
        &[json!({"type":"l2", "c":"BTC", "s":5})],
    );
    assert!(state.unsubscriptions.lock().await.is_empty());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reports_stale_book_deltas_while_quotes_flow() {
    let _capture_guard = lock_stale_log_capture().await;
    let logger = install_capturing_warn_logger();
    let state = TestServerState::default();
    *state.withhold_l2_book.lock().await = true;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 1;
    config.stream_health_check_interval_secs = 1;
    config.stale_stream_warning_cooldown_secs = 60;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    let bbo_updates = Arc::clone(&state.bbo_updates);

    let bbo_pump = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(50));
        loop {
            interval.tick().await;
            bbo_updates.notify_waiters();
        }
    });

    wait_until_async(
        || {
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::Quote(_))) => break true,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_until_async(
        || {
            let messages = logger.messages();
            let found_stale_book = messages.iter().any(|message| {
                message.contains("Hyperliquid book stream stale while bbo advances")
                    && message.contains("channel=deltas")
                    && message.contains("instrument_id=BTC-USD-PERP.HYPERLIQUID")
                    && message.contains("receive_age_ms=")
                    && message.contains("venue_age_ms=n/a")
                    && message.contains("stale_count=1")
                    && message.contains("action=warn")
            });
            let found_stale_quote = messages
                .iter()
                .any(|message| message.contains("stale") && message.contains("channel=quote"));
            async move { found_stale_book && !found_stale_quote }
        },
        Duration::from_secs(5),
    )
    .await;

    bbo_pump.abort();

    let messages = logger.messages();
    assert!(
        messages.iter().any(|message| {
            message.contains("Hyperliquid book stream stale while bbo advances")
                && message.contains("channel=deltas")
                && message.contains("instrument_id=BTC-USD-PERP.HYPERLIQUID")
        }),
        "stale book-deltas warning should be logged, messages were: {messages:?}",
    );
    assert!(
        messages
            .iter()
            .all(|message| !message.contains("stale") || !message.contains("channel=quote")),
        "flowing quote stream should not be reported stale, messages were: {messages:?}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_stale_book_recovery_resubscribes_without_reconnect() {
    let _capture_guard = lock_stale_log_capture().await;
    let logger = install_capturing_warn_logger();
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 1;
    config.stream_health_check_interval_secs = 1;
    config.stale_stream_warning_cooldown_secs = 60;
    config.stale_stream_recovery_enabled = true;
    config.stale_stream_recovery_cooldown_secs = 1;
    config.stale_stream_max_targeted_resubscribes = 1;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();
    let initial = wait_for_book_deltas(&mut rx).await;

    // The mock sends one snapshot per subscribe, so the stream goes quiet after each
    // one; a depth or BBO stream would reconnect on its second recovery action.
    wait_until_async(
        || {
            let state = state.clone();
            async move { count_l2_book(&state.unsubscriptions.lock().await) >= 2 }
        },
        Duration::from_secs(20),
    )
    .await;

    let recovered = wait_for_book_deltas(&mut rx).await;

    let messages = logger.messages();
    assert!(
        messages.iter().any(|message| {
            message.contains("action=recover")
                && message.contains("channel=deltas")
                && message.contains("instrument_id=BTC-USD-PERP.HYPERLIQUID")
        }),
        "stale delta book should start book recovery, messages were: {messages:?}",
    );
    assert!(
        messages
            .iter()
            .all(|message| !message.contains("action=reconnect")
                && !message.contains("Requested full WebSocket reconnect")),
        "book recovery must not escalate to a reconnect, messages were: {messages:?}",
    );
    assert_snapshot(&initial, instrument_id, 11);
    assert_snapshot(&recovered, instrument_id, 11);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_recovers_missing_initial_book_snapshot() {
    let state = TestServerState::default();
    *state.withhold_l2_book.lock().await = true;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 0;
    config.book_snapshot_timeout_secs = 1;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { count_l2_book(&state.unsubscriptions.lock().await) >= 1 }
        },
        Duration::from_secs(10),
    )
    .await;

    *state.withhold_l2_book.lock().await = false;
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscriptions = count_l2_book(&state.subscriptions.lock().await);
    let unsubscriptions = count_l2_book(&state.unsubscriptions.lock().await);
    assert_snapshot(&recovered, instrument_id, 11);
    assert_eq!(
        subscriptions,
        unsubscriptions + 1,
        "each replacement follows the initial subscribe with one unsubscribe",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_recovers_book_after_unparsable_frame() {
    let state = TestServerState::default();
    *state.invalid_l2_book.lock().await = true;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 0;
    config.book_snapshot_timeout_secs = 30;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();

    // Far inside the snapshot deadline, so only invalid frames can start recovery and fail its
    // first attempt early.
    wait_until_async(
        || {
            let state = state.clone();
            async move { count_l2_book(&state.unsubscriptions.lock().await) >= 2 }
        },
        Duration::from_secs(8),
    )
    .await;

    *state.invalid_l2_book.lock().await = false;
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscriptions = count_l2_book(&state.subscriptions.lock().await);
    let unsubscriptions = count_l2_book(&state.unsubscriptions.lock().await);
    assert_snapshot(&recovered, instrument_id, 11);
    assert_eq!(subscriptions, unsubscriptions + 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_recovers_book_snapshot_missing_after_reconnect() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 0;
    config.book_snapshot_timeout_secs = 1;

    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config))
        .unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();
    wait_for_book_deltas(&mut rx).await;

    // The reconnect replays the subscription, which now delivers no snapshot
    *state.withhold_l2_book.lock().await = true;
    let handle = registry
        .handle(
            *HYPERLIQUID_CLIENT_ID,
            Ustr::from("hyperliquid-data-streams"),
        )
        .unwrap();
    let reconnect = handle.request_reconnect();

    wait_until_async(
        || {
            let state = state.clone();
            async move { count_l2_book(&state.unsubscriptions.lock().await) >= 1 }
        },
        Duration::from_secs(15),
    )
    .await;

    *state.withhold_l2_book.lock().await = false;
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscriptions = count_l2_book(&state.subscriptions.lock().await);
    let unsubscriptions = count_l2_book(&state.unsubscriptions.lock().await);
    assert_eq!(reconnect, SocketReconnectRequestOutcome::Accepted);
    assert_snapshot(&recovered, instrument_id, 11);
    assert_eq!(
        subscriptions,
        unsubscriptions + 2,
        "the initial subscribe and the reconnect replay precede each replacement",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reconnect_replays_book_after_recovery() {
    let state = TestServerState::default();
    *state.withhold_l2_book.lock().await = true;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 0;
    config.book_snapshot_timeout_secs = 1;

    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config))
        .unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { count_l2_book(&state.unsubscriptions.lock().await) >= 1 }
        },
        Duration::from_secs(10),
    )
    .await;

    *state.withhold_l2_book.lock().await = false;
    wait_for_book_deltas(&mut rx).await;
    let subscriptions = count_l2_book(&state.subscriptions.lock().await);
    let unsubscriptions = count_l2_book(&state.unsubscriptions.lock().await);

    // A replacement keeps the stream in replay, so the reconnect alone restores the book
    let handle = registry
        .handle(
            *HYPERLIQUID_CLIENT_ID,
            Ustr::from("hyperliquid-data-streams"),
        )
        .unwrap();
    let reconnect = handle.request_reconnect();
    let replayed = wait_for_book_deltas(&mut rx).await;

    assert_eq!(reconnect, SocketReconnectRequestOutcome::Accepted);
    assert_snapshot(&replayed, instrument_id, 11);
    assert_eq!(
        count_l2_book(&state.subscriptions.lock().await),
        subscriptions + 1
    );
    assert_eq!(
        count_l2_book(&state.unsubscriptions.lock().await),
        unsubscriptions
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reset_forgets_book_subscriptions() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 0;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();
    wait_for_book_deltas(&mut rx).await;

    // The same client reconnects without the delta subscription
    client.reset().unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;
    client
        .subscribe_book_depth(book_depth_subscription(instrument_id))
        .unwrap();

    let mut deltas_after_reset = 0;
    wait_until_async(
        || {
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::BookDepth(_))) => break true,
                    Ok(DataEvent::Data(Data::BookDeltas(_))) => deltas_after_reset += 1,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };

            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(deltas_after_reset, 0);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_book_deltas_on_open_depth_stream_start_from_fresh_snapshot() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 0;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_depth(book_depth_subscription(instrument_id))
        .unwrap();

    let mut depth_only_deltas = 0;
    wait_until_async(
        || {
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::BookDepth(_))) => break true,
                    Ok(DataEvent::Data(Data::BookDeltas(_))) => depth_only_deltas += 1,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };

            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id))
        .unwrap();
    let deltas = wait_for_book_deltas(&mut rx).await;

    let subscriptions = count_l2_book(&state.subscriptions.lock().await);
    let unsubscriptions = count_l2_book(&state.unsubscriptions.lock().await);
    assert_eq!(
        depth_only_deltas, 0,
        "a depth-only stream must not emit deltas"
    );
    assert_snapshot(&deltas, instrument_id, 11);
    assert_eq!(subscriptions, 2);
    assert_eq!(unsubscriptions, 1);

    client.disconnect().await.unwrap();
}

fn book_depth_subscription(instrument_id: InstrumentId) -> SubscribeBookDepth {
    SubscribeBookDepth::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    )
}

fn book_deltas_subscription(instrument_id: InstrumentId) -> SubscribeBookDeltas {
    SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    )
}

fn count_l2_book(subscriptions: &[Value]) -> usize {
    subscriptions
        .iter()
        .filter(|subscription| subscription.get("type").and_then(Value::as_str) == Some("l2Book"))
        .count()
}

async fn wait_for_book_deltas(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> OrderBookDeltas {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);

    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timeout waiting for book deltas")
            .expect("data event channel closed");

        if let DataEvent::Data(Data::BookDeltas(deltas)) = event {
            return *deltas;
        }
    }
}

// Asserts one snapshot event group: a leading clear, then adds, closed by `F_LAST` once
fn assert_snapshot(deltas: &OrderBookDeltas, instrument_id: InstrumentId, len: usize) {
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;
    let flags: Vec<u8> = deltas.deltas.iter().map(|delta| delta.flags).collect();
    let mut expected = vec![snapshot; len];
    expected[len - 1] |= last;

    assert_eq!(deltas.instrument_id, instrument_id);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert!(
        deltas.deltas[1..]
            .iter()
            .all(|delta| delta.action == BookAction::Add)
    );
    assert_eq!(flags, expected);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_stale_quote_recovery_heals_without_reconnect() {
    let _capture_guard = lock_stale_log_capture().await;
    let logger = install_capturing_warn_logger();
    let state = TestServerState::default();
    *state.gate_bbo_messages.lock().await = true;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.stale_stream_receive_timeout_secs = 1;
    config.stream_health_check_interval_secs = 1;
    config.stale_stream_warning_cooldown_secs = 60;
    config.stale_stream_recovery_enabled = true;
    config.stale_stream_recovery_cooldown_secs = 1;
    config.stale_stream_max_targeted_resubscribes = u32::MAX;

    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|sub| sub.get("type").and_then(Value::as_str) == Some("bbo"))
                    .count()
                    == 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    state.initial_bbo_message.notify_one();
    wait_for_quote_event(&mut rx).await;

    wait_until_async(
        || {
            let state = state.clone();
            let messages = logger.messages();
            async move {
                let unsubscribed = state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|sub| sub.get("type").and_then(Value::as_str) == Some("bbo"));
                // >= 2 as a defensive monotonic predicate: correctness needs
                // only "a second bbo subscribe was observed", not an exact
                // count, and the unbounded resubscribe budget permits more.
                let resubscribed = state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .filter(|sub| sub.get("type").and_then(Value::as_str) == Some("bbo"))
                    .count()
                    >= 2;
                let decision_logged = messages.iter().any(|message| {
                    message.contains("action=resubscribe")
                        && message.contains("channel=quote")
                        && message.contains("instrument_id=BTC-USD-PERP.HYPERLIQUID")
                });
                unsubscribed && resubscribed && decision_logged
            }
        },
        Duration::from_secs(15),
    )
    .await;

    state.healing_bbo_message.notify_one();
    wait_for_quote_event(&mut rx).await;

    client.disconnect().await.unwrap();

    let messages = logger.messages();
    assert!(
        messages.iter().any(|message| {
            message.contains("action=resubscribe")
                && message.contains("channel=quote")
                && message.contains("instrument_id=BTC-USD-PERP.HYPERLIQUID")
        }),
        "targeted bbo resubscribe decision should be logged, messages were: {messages:?}",
    );
    assert!(
        messages
            .iter()
            .all(|message| !message.contains("action=reconnect")),
        "a healed stream must not escalate to reconnect, messages were: {messages:?}",
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_reset_clears_state() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();

    client.reset().unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.reset().unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instruments() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    *state.new_perp_listed.lock().await = true;

    let request = RequestInstruments::new(
        None,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        Some(*HYPERLIQUID_VENUE),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_instruments(request).unwrap();

    let events = recv_until_response(&mut rx).await;

    assert!(
        matches!(
            events.last(),
            Some(DataEvent::Response(DataResponse::Instruments(_)))
        ),
        "Expected Instruments response, was: {:?}",
        events.last()
    );
    assert_new_listing_published_before_response(&events);

    client.disconnect().await.unwrap();
}

fn submit_instrument_request(client: &HyperliquidDataClient, single: bool) -> UUID4 {
    if single {
        let request = btc_instrument_request();
        let id = request.request_id;
        client.request_instrument(request).unwrap();
        id
    } else {
        let request = instruments_request();
        let id = request.request_id;
        client.request_instruments(request).unwrap();
        id
    }
}

#[derive(Debug)]
struct InstrumentRequestActor {
    core: DataActorCore,
    handle: LiveNodeHandle,
    requests: Rc<RefCell<Vec<UUID4>>>,
    responses: Rc<RefCell<Vec<DataResponseEnvelope>>>,
}

nautilus_actor!(InstrumentRequestActor);

impl DataActor for InstrumentRequestActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let success = self.request_instrument(
            InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"),
            None,
            None,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
        )?;
        let missing = self.request_instrument(
            InstrumentId::from("MISSING-USD-PERP.HYPERLIQUID"),
            None,
            None,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
        )?;
        let group = self.request_group(vec![success, missing], None)?;
        self.requests.borrow_mut().extend([success, missing, group]);
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "hook errors are logged, so failed assertions must panic"
    )]
    fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
        assert!(response.completed());
        assert!(!self.core.is_pending_request(response.correlation_id()));
        self.responses.borrow_mut().push(response.clone());

        if self.requests.borrow().last() == Some(response.correlation_id()) {
            assert!(self.core.pending_requests().is_empty());
            self.handle.stop();
        }
        Ok(())
    }
}

#[rstest]
#[tokio::test]
async fn test_instrument_request_failure_completes_actor_and_group() {
    let addr = start_mock_server(TestServerState::default()).await;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let responses = Rc::new(RefCell::new(Vec::new()));
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_name("HyperliquidInstrumentRequests")
        .with_reconciliation(false)
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(HyperliquidDataClientFactory::new()),
            Box::new(create_data_client_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();
    node.add_actor(InstrumentRequestActor {
        core: DataActorCore::new(DataActorConfig::default()),
        handle: node.handle(),
        requests: requests.clone(),
        responses: responses.clone(),
    })
    .unwrap();

    tokio::time::timeout(Duration::from_secs(15), node.run())
        .await
        .expect("instrument requests and group must complete")
        .unwrap();
    let requests = requests.borrow();
    let responses = responses.borrow();
    assert_eq!(responses.len(), 3);
    for id in requests.iter() {
        assert_eq!(
            responses
                .iter()
                .filter(|r| r.correlation_id() == id)
                .count(),
            1
        );
    }
    let success = responses
        .iter()
        .find(|r| r.correlation_id() == &requests[0])
        .unwrap();
    assert!(success.failure_reason().is_none());
    assert!(matches!(
        success.response(),
        Some(DataResponse::Instrument(_))
    ));

    for id in &requests[1..] {
        let failure = responses.iter().find(|r| r.correlation_id() == id).unwrap();
        assert!(
            failure
                .failure_reason()
                .unwrap()
                .contains("MISSING-USD-PERP.HYPERLIQUID")
        );
        assert!(failure.response().is_none());
    }
}

#[rstest]
#[case::all(false)]
#[case::single(true)]
#[tokio::test]
async fn test_instrument_request_times_out_while_queued_and_recovers(#[case] single: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.http_timeout_secs = 1;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    // Hold the production refresh lock so the request cannot start HTTP work
    let update_guard = client.instrument_update_lock.lock().await;
    let before = *state.info_request_count.lock().await;
    let id = submit_instrument_request(&client, single);
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("queued request must reach its total deadline")
        .unwrap();
    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected queued request failure, was {event:?}");
    };
    assert_eq!(failure.request_id, id);
    assert!(failure.reason.contains("timed out"));
    assert!(failure.response.is_none());
    assert_eq!(*state.info_request_count.lock().await, before);

    drop(update_guard);
    let next_id = submit_instrument_request(&client, single);
    let events = recv_until_response(&mut rx).await;
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, DataEvent::RequestFailed(_)))
    );
    assert!(matches!(events.last(),
        Some(DataEvent::Response(response)) if response.correlation_id() == &next_id
    ));
    client.disconnect().await.unwrap();
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::all_disconnect(false, false)]
#[case::single_disconnect(true, false)]
#[case::all_reset(false, true)]
#[case::single_reset(true, true)]
#[tokio::test]
async fn test_instrument_refresh_reports_terminal_failures_and_recovers(
    #[case] single: bool,
    #[case] reset: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.http_timeout_secs = 3;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    for reason in [
        "no usable metadata",
        "failed to resolve perp collateral currency",
        "timed out",
    ] {
        let stall = reason == "timed out";
        *state.reject_info_requests.lock().await = reason == "no usable metadata";
        *state.spot_meta_unavailable.lock().await =
            reason == "failed to resolve perp collateral currency";
        *state.hold_next_all_perp_metas.lock().await = stall;
        let id = submit_instrument_request(&client, single);

        if stall {
            tokio::time::timeout(Duration::from_secs(5), state.all_perp_metas_held.notified())
                .await
                .unwrap();
        }
        let event = tokio::time::timeout(Duration::from_secs(6), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected request failure, was {event:?}");
        };
        assert_eq!(failure.request_id, id);
        assert!(failure.reason.contains(reason), "{}", failure.reason);
        assert!(failure.response.is_none());

        if stall {
            state.all_perp_metas_release.notify_one();
        }
    }

    *state.new_perp_listed.lock().await = true;
    let id = submit_instrument_request(&client, single);
    let events = recv_until_response(&mut rx).await;
    let Some(DataEvent::Response(response)) = events.last() else {
        panic!("expected successful response: {events:?}");
    };
    assert_eq!(*response.correlation_id(), id);
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, DataEvent::RequestFailed(_)))
    );
    assert_new_listing_published_before_response(&events);

    *state.hold_next_all_perp_metas.lock().await = true;
    let id = submit_instrument_request(&client, single);
    tokio::time::timeout(Duration::from_secs(5), state.all_perp_metas_held.notified())
        .await
        .unwrap();

    if reset {
        client.reset().unwrap();
    }

    client.disconnect().await.unwrap();
    let event = rx.try_recv().unwrap();
    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected cancelled request, was {event:?}");
    };
    assert_eq!(failure.request_id, id);
    assert!(failure.reason.contains("cancelled"));
    state.all_perp_metas_release.notify_one();
    let before = *state.info_request_count.lock().await;
    assert!(
        if single {
            client.request_instrument(btc_instrument_request())
        } else {
            client.request_instruments(instruments_request())
        }
        .is_err()
    );
    assert_eq!(*state.info_request_count.lock().await, before);
    assert!(rx.try_recv().is_err());

    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;
    let id = submit_instrument_request(&client, single);
    let events = recv_until_response(&mut rx).await;
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, DataEvent::RequestFailed(_)))
    );
    assert!(
        matches!(events.last(), Some(DataEvent::Response(response)) if response.correlation_id() == &id)
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instrument() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    // requesting an already-known market still fetches the whole universe, so it
    // is the path that can discover a new listing first
    *state.new_perp_listed.lock().await = true;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_instrument(request).unwrap();

    let events = recv_until_response(&mut rx).await;

    assert!(
        matches!(
            events.last(),
            Some(DataEvent::Response(DataResponse::Instrument(_)))
        ),
        "Expected Instrument response, was: {:?}",
        events.last()
    );
    assert_new_listing_published_before_response(&events);

    client.disconnect().await.unwrap();
}

fn instrument_statuses(events: &[DataEvent]) -> Vec<InstrumentStatus> {
    events
        .iter()
        .filter_map(|event| match event {
            DataEvent::Data(Data::InstrumentStatus(status)) => Some(*status),
            _ => None,
        })
        .collect()
}

fn instrument_status_subscription(instrument_id: InstrumentId) -> SubscribeInstrumentStatus {
    SubscribeInstrumentStatus::new(
        instrument_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

#[rstest]
#[case::listed(false, MarketStatusAction::Trading)]
#[case::delisted(true, MarketStatusAction::Close)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_instrument_status_emits_current_status(
    #[case] delisted: bool,
    #[case] expected: MarketStatusAction,
) {
    let state = TestServerState::default();
    *state.btc_delisted.lock().await = delisted;
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_instrument_status(instrument_status_subscription(instrument_id))
        .unwrap();

    let events: Vec<DataEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let statuses = instrument_statuses(&events);
    assert_eq!(statuses.len(), 1, "events: {events:?}");
    assert_eq!(statuses[0].instrument_id, instrument_id);
    assert_eq!(statuses[0].action, expected);
    assert_eq!(
        statuses[0].is_trading,
        Some(expected == MarketStatusAction::Trading)
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_instrument_refresh_emits_status_change_for_subscribed() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let btc_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_instrument_status(instrument_status_subscription(btc_id))
        .unwrap();

    while rx.try_recv().is_ok() {}

    // an unchanged universe emits no status
    client.request_instruments(instruments_request()).unwrap();
    let events = recv_until_response(&mut rx).await;
    assert!(
        instrument_statuses(&events).is_empty(),
        "events: {events:?}"
    );

    *state.btc_delisted.lock().await = true;
    client.request_instruments(instruments_request()).unwrap();
    let events = recv_until_response(&mut rx).await;
    let statuses = instrument_statuses(&events);
    assert_eq!(statuses.len(), 1, "events: {events:?}");
    assert_eq!(statuses[0].instrument_id, btc_id);
    assert_eq!(statuses[0].action, MarketStatusAction::Close);
    assert_eq!(statuses[0].is_trading, Some(false));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::disconnect(false)]
#[case::reset(true)]
#[tokio::test]
async fn test_data_client_periodic_instrument_refresh_survives_reconnect(#[case] reset: bool) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    config.update_instruments_interval_mins = 1;
    config.stream_health_check_interval_secs = 0;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    let btc_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");

    for (size_precision, request_refresh) in [(4, true), (5, false)] {
        connect_with_refresh(&mut client).await;
        let started = tokio::time::Instant::now();

        while rx.try_recv().is_ok() {}
        let before = *state.all_perp_metas_request_count.lock().await;
        connect_with_refresh(&mut client).await;
        assert_eq!(*state.all_perp_metas_request_count.lock().await, before);
        *state.btc_size_decimals_changed.lock().await = size_precision == 4;

        // Only the post-reconnect refresh needs to wait for the periodic timer
        if request_refresh {
            client.request_instruments(instruments_request()).unwrap();
        } else {
            advance_refresh_clock(Duration::from_secs(59).saturating_sub(started.elapsed())).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(100), rx.recv())
                    .await
                    .is_err()
            );
            assert_eq!(*state.all_perp_metas_request_count.lock().await, before);
            advance_refresh_clock(Duration::from_secs(60).saturating_sub(started.elapsed())).await;
        }

        let refreshed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(DataEvent::Data(Data::Instrument(instrument))) = rx.recv().await
                    && instrument.id() == btc_id
                {
                    break instrument;
                }
            }
        })
        .await
        .expect("periodic refresh must publish the changed BTC definition");

        wait_until_async(
            || async { *state.all_perp_metas_request_count.lock().await == before + 2 },
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(refreshed.size_precision(), size_precision);
        assert_eq!(
            refreshed
                .info()
                .and_then(|info| info.get_u64(ASSET_INDEX_INFO_KEY)),
            Some(0),
        );

        if reset {
            client.reset().unwrap();
        }

        client.disconnect().await.unwrap();
        let stopped = *state.all_perp_metas_request_count.lock().await;
        assert_eq!(stopped, before + 2);
        assert!(client.is_disconnected());
    }
}

#[rstest]
#[case::partial(false)]
#[case::fallback_only(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_instrument_refresh_keeps_status_on_partial_perp_load(
    #[case] spot_meta_unavailable: bool,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let btc_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let tsla_id = InstrumentId::from("xyz:TSLA-USD-PERP.HYPERLIQUID");
    for instrument_id in [btc_id, tsla_id] {
        client
            .subscribe_instrument_status(instrument_status_subscription(instrument_id))
            .unwrap();
    }

    let events: Vec<DataEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        instrument_statuses(&events)
            .iter()
            .any(|s| s.instrument_id == tsla_id && s.action == MarketStatusAction::Trading),
        "events: {events:?}"
    );

    // the `meta` fallback only returns the standard dex, so perps are not fully loaded
    *state.all_perp_metas_unavailable.lock().await = true;
    *state.spot_meta_unavailable.lock().await = spot_meta_unavailable;
    *state.btc_delisted.lock().await = true;
    client.request_instruments(instruments_request()).unwrap();
    let events = recv_until_response(&mut rx).await;
    let statuses = instrument_statuses(&events);
    assert_eq!(statuses.len(), 1, "events: {events:?}");
    assert_eq!(statuses[0].instrument_id, btc_id);
    assert_eq!(statuses[0].action, MarketStatusAction::Close);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_unsubscribe_instrument_status_stops_emitting() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let btc_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_instrument_status(instrument_status_subscription(btc_id))
        .unwrap();
    client
        .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
            btc_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    while rx.try_recv().is_ok() {}

    *state.btc_delisted.lock().await = true;
    client.request_instruments(instruments_request()).unwrap();
    let events = recv_until_response(&mut rx).await;
    assert!(
        instrument_statuses(&events).is_empty(),
        "events: {events:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let request = RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_book_snapshot(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for book snapshot response")
        .expect("channel closed");

    match event {
        DataEvent::Response(DataResponse::Book(book_response)) => {
            assert_eq!(book_response.instrument_id, instrument_id);
            let book = &book_response.data;
            assert!(book.best_bid_price().is_some(), "book should have bids");
            assert!(book.best_ask_price().is_some(), "book should have asks");
        }
        other => panic!("Expected Book response, was: {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot_with_depth() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let request = RequestBookSnapshot::new(
        instrument_id,
        Some(NonZeroUsize::new(2).unwrap()),
        Some(*HYPERLIQUID_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_book_snapshot(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for book snapshot response")
        .expect("channel closed");

    match event {
        DataEvent::Response(DataResponse::Book(book_response)) => {
            let book = &book_response.data;
            // The fixture has 5 levels per side; depth=2 should limit to 2
            let bid_count = book.bids(None).count();
            let ask_count = book.asks(None).count();
            assert_eq!(bid_count, 2, "should have 2 bid levels with depth=2");
            assert_eq!(ask_count, 2, "should have 2 ask levels with depth=2");
        }
        other => panic!("Expected Book response, was: {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::trades(None, None, &["300001", "300002", "300003"], None)]
#[case::empty(Some((StatusCode::OK, json!([]))), None, &[], None)]
#[case::epoch(
    None,
    Some(Timestamp::UNIX_EPOCH),
    &[],
    Some("Requested window for BTC-USD-PERP.HYPERLIQUID ends before the recent trades snapshot, \
          which starts at 2026-02-01T03:20:00.000000000Z"),
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_trades(
    #[case] recent_trades_response: Option<(StatusCode, Value)>,
    #[case] end: Option<Timestamp>,
    #[case] expected_ids: &[&str],
    #[case] expected_warning: Option<&str>,
) {
    let _capture = lock_stale_log_capture().await;
    let logger = install_capturing_warn_logger();

    let state = TestServerState {
        recent_trades_response,
        ..TestServerState::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let request_id = UUID4::new();

    let cmd = RequestTrades::new(
        instrument_id,
        None,
        end,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );
    client.request_trades(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for trades response")
        .expect("channel closed");

    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::Trades(response)) = event else {
        panic!("Expected Trades response, was: {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *HYPERLIQUID_CLIENT_ID);
    assert_eq!(response.instrument_ids, [instrument_id]);
    assert_eq!(response.end, end.map(UnixNanos::from));
    assert_eq!(
        response
            .data
            .iter()
            .map(|trade| trade.trade_id.as_str())
            .collect::<Vec<_>>(),
        expected_ids,
    );
    assert!(
        response
            .data
            .windows(2)
            .all(|pair| pair[0].ts_event <= pair[1].ts_event)
    );
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );

    let messages = logger.messages();
    let warnings: Vec<_> = messages
        .iter()
        .filter(|message| message.starts_with("Requested window for "))
        .map(String::as_str)
        .collect();
    assert_eq!(warnings, expected_warning.as_slice());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_bars_filters_unfinished_candle() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let bar_type = BarType::from("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL");
    let limit = NonZeroUsize::new(usize::try_from(4_294_967_296_u64).unwrap_or(usize::MAX));

    let request = RequestBars::new(
        bar_type,
        None,
        None,
        limit,
        Some(*HYPERLIQUID_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_bars(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for bars response")
        .expect("channel closed");

    match event {
        DataEvent::Response(DataResponse::Bars(bars_response)) => {
            assert_eq!(bars_response.bar_type, bar_type);
            assert_eq!(bars_response.data.len(), 1);

            let bar = bars_response.data[0];
            assert_eq!(bar.ts_event, UnixNanos::from(1_703_875_200_000_000_000));
            assert_eq!(bar.ts_init, UnixNanos::from(1_703_875_260_000_000_000));
        }
        other => panic!("Expected Bars response, was: {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case("BID")]
#[case("ASK")]
#[case("MID")]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_bars_rejects_quote_price_types(#[case] price_type: &str) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let bar_type =
        BarType::from(format!("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-{price_type}-EXTERNAL").as_str());
    let request_id = UUID4::new();

    let request = RequestBars::new(
        bar_type,
        None,
        None,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_bars(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for bars failure")
        .expect("channel closed");
    client.disconnect().await.unwrap();

    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected failed bar request, was: {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        format!("bar request failed: Hyperliquid candles do not support {price_type} bars")
    );
    assert!(failure.response.is_none());
    assert!(state.candle_snapshot_requests.lock().await.is_empty());
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

const BAR_WINDOW_END_MS: i64 = 1_740_000_000_000;
const MONTHLY_CANDLE_FIXTURE: &str = "http_candle_snapshot_btc_monthly.json";

#[rstest]
#[case::weekly(
    "1-WEEK",
    "1w",
    None,
    BAR_WINDOW_END_MS,
    1_135_200_000_000,
    Some(("http_candle_snapshot_btc_weekly.json", 0))
)]
#[case::monthly(
    "1-MONTH",
    "1M",
    None,
    3_000_000_000_000,
    408_000_000_000,
    Some((MONTHLY_CANDLE_FIXTURE, 0))
)]
#[case::weekly_saturation("1-WEEK", "1w", None, 600_000_000_000, 0, None)]
#[case::epoch("1-WEEK", "1w", Some(0), 0, 0, None)]
#[case::monthly_saturation(
    "1-MONTH",
    "1M",
    None,
    BAR_WINDOW_END_MS,
    0,
    Some((MONTHLY_CANDLE_FIXTURE, 0))
)]
#[case::explicit_bounds(
    "1-MONTH",
    "1M",
    Some(1_731_456_000_000),
    BAR_WINDOW_END_MS,
    1_731_455_999_999,
    Some((MONTHLY_CANDLE_FIXTURE, 1))
)]
#[case::three_day(
    "3-DAY",
    "3d",
    None,
    BAR_WINDOW_END_MS,
    1_480_800_000_000,
    Some(("http_candle_snapshot_btc_three_day.json", 0))
)]
#[tokio::test]
async fn test_data_client_request_bars_interval_window(
    #[case] resolution: &str,
    #[case] interval: &str,
    #[case] start_ms: Option<i64>,
    #[case] end_ms: i64,
    #[case] expected_start_ms: u64,
    #[case] fixture: Option<(&str, usize)>,
) {
    let bar_type =
        BarType::from(format!("BTC-USD-PERP.HYPERLIQUID-{resolution}-LAST-EXTERNAL").as_str());
    let candles = fixture.map_or_else(|| json!([]), |(name, _)| load_json(name));
    let expected = fixture.map(|(_, index)| {
        let rows = candles.as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let row = &rows[index];

        let open = Price::from(row["o"].as_str().unwrap());
        let high = Price::from(row["h"].as_str().unwrap());
        let low = Price::from(row["l"].as_str().unwrap());
        let close = Price::from(row["c"].as_str().unwrap());
        let volume = Quantity::from(row["v"].as_str().unwrap());
        let ts_event = UnixNanos::from_millis(row["t"].as_u64().unwrap());
        let ts_init = UnixNanos::from_millis(row["T"].as_u64().unwrap() + 1);
        Bar::new(bar_type, open, high, low, close, volume, ts_event, ts_init)
    });

    let state = TestServerState {
        candle_snapshot: Some(candles),
        ..Default::default()
    };

    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let request_id = UUID4::new();
    let start = start_ms.map(|ms| Timestamp::from_millisecond(ms).unwrap());
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    let request = RequestBars::new(
        bar_type,
        start,
        Some(end),
        NonZeroUsize::new(1),
        Some(*HYPERLIQUID_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_bars(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for bars response")
        .expect("channel closed");
    client.disconnect().await.unwrap();

    let expected_request = json!({
        "type": "candleSnapshot",
        "req": {
            "coin": "BTC",
            "interval": interval,
            "startTime": expected_start_ms,
            "endTime": end_ms
        }
    });
    assert_eq!(
        *state.candle_snapshot_requests.lock().await,
        [expected_request]
    );

    let DataEvent::Response(DataResponse::Bars(response)) = event else {
        panic!("Expected Bars response, was: {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *HYPERLIQUID_CLIENT_ID);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(
        response.start,
        start_ms.and_then(UnixNanos::from_millis_checked)
    );
    assert_eq!(response.end, UnixNanos::from_millis_checked(end_ms));

    assert_eq!(&response.data[..], expected.as_slice());
}

#[derive(Debug, Clone, Copy)]
enum SpawnedRequest {
    Bars,
    Trades,
    PublicTrades,
    FundingRates,
    BookSnapshot,
}

fn submit_spawned_request(
    client: &HyperliquidDataClient,
    kind: SpawnedRequest,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
) -> anyhow::Result<UUID4> {
    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let request_id = UUID4::new();
    let client_id = Some(*HYPERLIQUID_CLIENT_ID);
    let ts_init = UnixNanos::default();

    match kind {
        SpawnedRequest::Bars => client.request_bars(RequestBars::new(
            BarType::from("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL"),
            start,
            end,
            None,
            client_id,
            request_id,
            ts_init,
            None,
        )),
        SpawnedRequest::Trades => client.request_trades(RequestTrades::new(
            instrument_id,
            start,
            end,
            None,
            client_id,
            request_id,
            ts_init,
            None,
        )),
        SpawnedRequest::PublicTrades => client.request_data(RequestCustomData::new(
            *HYPERLIQUID_CLIENT_ID,
            public_trade_data_type(instrument_id),
            start,
            end,
            None,
            request_id,
            ts_init,
            None,
        )),
        SpawnedRequest::FundingRates => client.request_funding_rates(RequestFundingRates::new(
            instrument_id,
            start,
            end,
            None,
            client_id,
            request_id,
            ts_init,
            None,
        )),
        SpawnedRequest::BookSnapshot => client.request_book_snapshot(RequestBookSnapshot::new(
            instrument_id,
            None,
            client_id,
            request_id,
            ts_init,
            None,
        )),
    }?;

    Ok(request_id)
}

#[rstest]
#[case::bars(SpawnedRequest::Bars)]
#[case::trades(SpawnedRequest::Trades)]
#[case::public_trades(SpawnedRequest::PublicTrades)]
#[case::funding_rates(SpawnedRequest::FundingRates)]
#[case::book_snapshot(SpawnedRequest::BookSnapshot)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_failure_completes_request(#[case] kind: SpawnedRequest) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    *state.reject_info_requests.lock().await = true;
    let id = submit_spawned_request(&client, kind, None, None).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("failed request must complete")
        .unwrap();
    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected request failure, was {event:?}");
    };
    assert_eq!(failure.request_id, id);
    assert!(
        failure.reason.contains("request failed"),
        "{}",
        failure.reason
    );
    assert!(failure.response.is_none());

    client.disconnect().await.unwrap();
    let before = *state.info_request_count.lock().await;
    assert!(submit_spawned_request(&client, kind, None, None).is_err());
    assert_eq!(*state.info_request_count.lock().await, before);
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::bars(SpawnedRequest::Bars)]
#[case::trades(SpawnedRequest::Trades)]
#[case::public_trades(SpawnedRequest::PublicTrades)]
#[case::funding_rates(SpawnedRequest::FundingRates)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_history_rejects_unrepresentable_bounds(#[case] kind: SpawnedRequest) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;
    let request_count = *state.info_request_count.lock().await;

    let invalid_bounds = [
        (-1, "DateTime timestamp cannot be negative: -1"),
        (
            i128::from(u64::MAX) + 1,
            "DateTime timestamp out of range for UnixNanos: 18446744073709551616",
        ),
    ];

    for (nanos, detail) in invalid_bounds {
        let invalid = Timestamp::from_nanosecond(nanos).unwrap();
        for (start, end, bound) in [(Some(invalid), None, "start"), (None, Some(invalid), "end")] {
            let request_id = submit_spawned_request(&client, kind, start, end).unwrap();
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("invalid history request must complete")
                .unwrap();

            let DataEvent::RequestFailed(failure) = event else {
                panic!("Expected invalid history request to fail, was {event:?}");
            };

            assert_eq!(failure.request_id, request_id);
            assert_eq!(failure.reason, format!("Invalid history {bound}: {detail}"));
            assert!(failure.response.is_none());
        }
    }

    client.disconnect().await.unwrap();
    assert_eq!(*state.info_request_count.lock().await, request_count);
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

const SEEDED_BAR_TYPE: &str = "BTC-USD-PERP.HYPERLIQUID-1-TICK-LAST-INTERNAL";

#[derive(Debug)]
struct BarRequestActor {
    core: DataActorCore,
    handle: LiveNodeHandle,
    trade_messages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    trade_updates: Arc<tokio::sync::Notify>,
    request: Rc<RefCell<Option<UUID4>>>,
    responses: Rc<RefCell<Vec<DataResponseEnvelope>>>,
    bars: Rc<RefCell<Vec<Bar>>>,
}

nautilus_actor!(BarRequestActor);

impl DataActor for BarRequestActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let params: Params = serde_json::from_value(json!({
            "bar_types": [SEEDED_BAR_TYPE],
            "update_subscriptions": true,
        }))?;

        let id = self.request_bars(
            BarType::from("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL"),
            None,
            None,
            None,
            Some(*HYPERLIQUID_CLIENT_ID),
            Some(params),
        )?;
        self.request.replace(Some(id));
        self.subscribe_bars(
            BarType::from(SEEDED_BAR_TYPE),
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
        );
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "hook errors are logged, so failed assertions must panic"
    )]
    fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
        assert!(response.completed());
        assert!(!self.core.is_pending_request(response.correlation_id()));
        self.responses.borrow_mut().push(response.clone());

        // Source data after the failed seed must reach the subscription live
        self.trade_messages
            .try_lock()
            .map_err(anyhow::Error::from)?
            .push(json!({
                "channel": "trades",
                "data": [{
                    "coin": "BTC",
                    "side": "A",
                    "px": "98500.00",
                    "sz": "0.25",
                    "hash": "0xdef456",
                    "time": 1_703_875_260_000_u64,
                    "tid": 100_002_u64,
                    "users": ["0xbuyer", "0xseller"]
                }]
            }));
        self.trade_updates.notify_one();
        Ok(())
    }

    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        self.bars.borrow_mut().push(*bar);
        if bar.close == Price::from("98500.00") {
            self.handle.stop();
        }
        Ok(())
    }
}

#[rstest]
#[tokio::test]
async fn test_bar_request_failure_completes_actor() {
    let state = TestServerState::default();
    *state.fail_candles_after_trades_subscription.lock().await = true;
    let addr = start_mock_server(state.clone()).await;
    let request = Rc::new(RefCell::new(None));
    let responses = Rc::new(RefCell::new(Vec::new()));
    let bars = Rc::new(RefCell::new(Vec::new()));
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_name("HyperliquidBarRequests")
        .with_reconciliation(false)
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(HyperliquidDataClientFactory::new()),
            Box::new(create_data_client_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();
    node.add_actor(BarRequestActor {
        core: DataActorCore::new(DataActorConfig::default()),
        handle: node.handle(),
        trade_messages: state.compact_messages.clone(),
        trade_updates: state.compact_updates.clone(),
        request: request.clone(),
        responses: responses.clone(),
        bars: bars.clone(),
    })
    .unwrap();

    tokio::time::timeout(Duration::from_secs(15), node.run())
        .await
        .expect("failed bar request must complete")
        .unwrap();
    let responses = responses.borrow();
    assert_eq!(responses.len(), 1);
    assert_eq!(Some(*responses[0].correlation_id()), *request.borrow());
    assert!(
        responses[0]
            .failure_reason()
            .unwrap()
            .contains("bar request failed")
    );
    assert!(responses[0].response().is_none());
    assert!(bars.borrow().iter().any(|bar| {
        bar.bar_type == BarType::from(SEEDED_BAR_TYPE) && bar.close == Price::from("98500.00")
    }));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_unsupported_custom_data() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let data_type = open_interest_data_type(instrument_id);

    let request = RequestCustomData::new(
        *HYPERLIQUID_CLIENT_ID,
        data_type,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let requests_before = *state.info_request_count.lock().await;
    let result = client.request_data(request);
    client.disconnect().await.unwrap();

    let error = result.expect_err("unsupported custom data request must be refused");
    assert_eq!(
        error.to_string(),
        "Unsupported Hyperliquid custom data request: HyperliquidOpenInterest",
    );
    assert_eq!(*state.info_request_count.lock().await, requests_before);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty),
    ));
}

#[rstest]
#[case::trades(None, None, &["300001", "300002", "300003"], None)]
#[case::empty(Some((StatusCode::OK, json!([]))), None, &[], None)]
#[case::epoch(
    None,
    Some(Timestamp::UNIX_EPOCH),
    &[],
    Some("Requested window for BTC-USD-PERP.HYPERLIQUID ends before the recent public trades \
          snapshot, which starts at 2026-02-01T03:20:00.000000000Z"),
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_public_trades(
    #[case] recent_trades_response: Option<(StatusCode, Value)>,
    #[case] end: Option<Timestamp>,
    #[case] expected_ids: &[&str],
    #[case] expected_warning: Option<&str>,
) {
    let _capture = lock_stale_log_capture().await;
    let logger = install_capturing_warn_logger();

    let state = TestServerState {
        recent_trades_response,
        ..TestServerState::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");

    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    let data_type = DataType::new("HyperliquidPublicTrade", Some(metadata), None);
    let request_id = UUID4::new();
    client
        .request_data(RequestCustomData::new(
            *HYPERLIQUID_CLIENT_ID,
            data_type.clone(),
            None,
            end,
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for public trades response")
        .expect("channel closed");
    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("Expected custom data response, was: {event:?}");
    };

    let rows = response
        .data
        .as_ref()
        .downcast_ref::<Vec<CustomData>>()
        .expect("expected Vec<CustomData> payload");
    let expected_identifier = instrument_id.to_string();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *HYPERLIQUID_CLIENT_ID);
    assert_eq!(response.venue, Some(*HYPERLIQUID_VENUE));
    assert_eq!(response.end, end.map(UnixNanos::from));
    assert_eq!(data_type.identifier(), None);
    assert_eq!(response.data_type.type_name(), data_type.type_name());
    assert_eq!(response.data_type.metadata(), data_type.metadata());
    assert_eq!(
        response.data_type.identifier(),
        Some(expected_identifier.as_str()),
    );

    let mut trades = Vec::new();

    for custom in rows {
        assert_eq!(custom.data_type.type_name(), data_type.type_name());
        assert_eq!(custom.data_type.metadata(), data_type.metadata());
        assert_eq!(
            custom.data_type.identifier(),
            Some(expected_identifier.as_str()),
        );
        trades.push(
            custom
                .data
                .as_any()
                .downcast_ref::<HyperliquidPublicTrade>()
                .unwrap(),
        );
    }

    assert_eq!(
        trades
            .iter()
            .map(|trade| trade.trade_id.as_str())
            .collect::<Vec<_>>(),
        expected_ids
    );

    if let Some(trade) = trades.first() {
        assert_eq!(trade.buyer, "0xbuyer1");
        assert_eq!(trade.seller, "0xseller1");
    }

    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );

    let messages = logger.messages();
    let warnings: Vec<_> = messages
        .iter()
        .filter(|message| message.starts_with("Requested window for "))
        .map(String::as_str)
        .collect();
    assert_eq!(warnings, expected_warning.as_slice());
}

fn recent_trades_error_state(status: StatusCode) -> TestServerState {
    TestServerState {
        recent_trades_response: Some((status, json!({"error": "recentTrades unavailable"}))),
        ..TestServerState::default()
    }
}

fn spot_history_state() -> TestServerState {
    let mut spot_meta = spot_meta_fixture();
    spot_meta["tokens"].as_array_mut().unwrap().push(json!({
        "name": "HYPE", "index": 150, "szDecimals": 2, "weiDecimals": 8,
        "tokenId": "0x96", "isCanonical": true,
    }));
    spot_meta["universe"].as_array_mut().unwrap().extend([
        json!({"name": "@107", "tokens": [150, 0], "index": 107, "isCanonical": true}),
        json!({"name": "@232", "tokens": [150, 360], "index": 232, "isCanonical": false}),
    ]);

    TestServerState {
        spot_meta: Some(spot_meta),
        recent_trades_response: Some((
            StatusCode::OK,
            json!([{
                "coin": "@232", "side": "B", "px": "19.123456", "sz": "1.25",
                "hash": "0xhash", "time": 1_703_875_230_000_u64, "tid": 1234,
                "users": ["0xbuyer", "0xseller"],
            }]),
        )),
        candle_snapshot: Some(json!([{
            "s": "@232", "i": "1m", "t": 1_703_875_200_000_u64, "T": 1_703_875_259_999_u64,
            "o": "19.01", "h": "19.21", "l": "18.98", "c": "19.123456", "v": "2.75", "n": 2,
        }])),
        ..TestServerState::default()
    }
}

#[rstest]
#[tokio::test]
async fn test_http_spot_history_uses_exact_instrument() {
    let state = spot_history_state();
    let addr = start_mock_server(state.clone()).await;
    let mut http = HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 5, None).unwrap();
    http.set_base_info_url(format!("http://{addr}/info"));
    let instruments = http.request_instruments().await.unwrap();
    assert!(
        instruments.iter().any(|instrument| {
            instrument.id() == InstrumentId::from("HYPE-USDC-SPOT.HYPERLIQUID")
        })
    );

    for instrument in &instruments {
        http.cache_instrument(instrument);
    }

    let instrument_id = InstrumentId::from("HYPE-USDH-SPOT.HYPERLIQUID");
    let bar_type = BarType::from("HYPE-USDH-SPOT.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL");
    let trades = http
        .request_public_trades(instrument_id, None, None, None)
        .await
        .unwrap();
    let bars = http.request_bars(bar_type, None, None, None).await.unwrap();

    assert_eq!(
        *state.recent_trades_requests.lock().await,
        [json!({"type": "recentTrades", "coin": "@232"})],
    );
    let candles = state.candle_snapshot_requests.lock().await;
    assert_eq!(candles.len(), 1);
    assert_eq!(candles[0]["req"]["coin"], "@232");
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].instrument_id, instrument_id);
    assert_eq!(trades[0].price, Price::from("19.123456"));
    assert_eq!(trades[0].trade_id, "1234");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].bar_type, bar_type);
    assert_eq!(bars[0].close, Price::from("19.123456"));
}

#[rstest]
#[case::missing("HYPE-EURC-SPOT.HYPERLIQUID")]
#[case::wrong_venue("HYPE-USDH-SPOT.BYBIT")]
#[case::noncanonical_outcome("020-YES-OUTCOME.HYPERLIQUID")]
#[tokio::test]
async fn test_http_history_rejects_unknown_instrument(#[case] id: &str) {
    let state = spot_history_state();
    let addr = start_mock_server(state.clone()).await;
    let mut http = HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 5, None).unwrap();
    http.set_base_info_url(format!("http://{addr}/info"));
    for instrument in http.request_instruments().await.unwrap() {
        http.cache_instrument(&instrument);
    }

    let instrument_id = InstrumentId::from(id);
    let bar_type: BarType = format!("{id}-1-MINUTE-LAST-EXTERNAL").parse().unwrap();
    let trades = http
        .request_public_trades(instrument_id, None, None, None)
        .await;
    let bars = http.request_bars(bar_type, None, None, None).await;

    assert!(state.recent_trades_requests.lock().await.is_empty());
    assert!(state.candle_snapshot_requests.lock().await.is_empty());
    assert_eq!(http.get_asset_index("20-YES-OUTCOME"), None);
    let expected = format!("instrument not found in cache: {instrument_id}");
    assert!(matches!(trades, Err(Error::BadRequest(reason)) if reason == expected));
    assert!(matches!(bars, Err(Error::BadRequest(reason)) if reason == expected));
}

#[rstest]
#[case::matching("HYPE-USDH-SPOT.HYPERLIQUID", "HYPE-USDC-SPOT,HYPE-USDH-SPOT", true)]
#[case::excluded("HYPE-USDH-SPOT.HYPERLIQUID", "HYPE-USDC-SPOT", false)]
#[case::missing("HYPE-EURC-SPOT.HYPERLIQUID", "HYPE-USDC-SPOT,HYPE-USDH-SPOT", false)]
#[case::wrong_venue("HYPE-USDH-SPOT.BYBIT", "HYPE-USDC-SPOT,HYPE-USDH-SPOT", false)]
#[tokio::test]
async fn test_data_client_public_trade_history_uses_loaded_scope(
    #[case] id: &str,
    #[case] symbols: &str,
    #[case] in_scope: bool,
) {
    let state = spot_history_state();
    let addr = start_mock_server(state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_data_client_config(addr);
    let expected_symbols = symbols.split(',').collect::<Vec<_>>();
    config.instrument_provider.filters =
        serde_json::from_value(json!({"symbols": expected_symbols})).unwrap();
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let mut loaded = Vec::new();

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            loaded.push(instrument.symbol().to_string());
        }
    }

    loaded.sort_unstable();
    assert_eq!(loaded, expected_symbols);

    let instrument_id = InstrumentId::from(id);
    let data_type = public_trade_data_type(instrument_id);
    let request_id = UUID4::new();
    client
        .request_data(RequestCustomData::new(
            *HYPERLIQUID_CLIENT_ID,
            data_type.clone(),
            None,
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for public trade history")
        .expect("channel closed");
    client.disconnect().await.unwrap();

    if in_scope {
        assert_eq!(
            *state.recent_trades_requests.lock().await,
            [json!({"type": "recentTrades", "coin": "@232"})],
        );

        let DataEvent::Response(DataResponse::Data(response)) = event else {
            panic!("Expected custom data response, was: {event:?}");
        };

        let rows = response
            .data
            .as_ref()
            .downcast_ref::<Vec<CustomData>>()
            .unwrap();
        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.data_type, data_type);
        assert_eq!(rows.len(), 1);
        let trade = rows[0]
            .data
            .as_any()
            .downcast_ref::<HyperliquidPublicTrade>()
            .unwrap();
        assert_eq!(trade.instrument_id, instrument_id);
        assert_eq!(trade.price, Price::from("19.123456"));
        assert_eq!(trade.trade_id, "1234");
    } else {
        assert!(state.recent_trades_requests.lock().await.is_empty());

        let DataEvent::RequestFailed(failure) = event else {
            panic!("Expected public trade request failure, was: {event:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            format!("instrument not found in cache: {instrument_id}")
        );
        assert!(failure.response.is_none());
    }

    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::trades(SpawnedRequest::Trades, "trades")]
#[case::public_trades(SpawnedRequest::PublicTrades, "public trades")]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_trades_endpoint_unavailable(
    #[case] kind: SpawnedRequest,
    #[case] description: &str,
) {
    let addr = start_mock_server(recent_trades_error_state(StatusCode::UNPROCESSABLE_ENTITY)).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let request_id = submit_spawned_request(&client, kind, None, None).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for request completion")
        .expect("channel closed");
    client.disconnect().await.unwrap();

    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected request failure, was: {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        format!(
            "{description} request failed for BTC-USD-PERP.HYPERLIQUID: HTTP error 422: {{\"error\":\"recentTrades unavailable\"}}"
        ),
    );
    assert!(failure.response.is_none());
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::unprocessable(StatusCode::UNPROCESSABLE_ENTITY)]
#[case::not_found(StatusCode::NOT_FOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_http_request_public_trades_error(#[case] status: StatusCode) {
    let addr = start_mock_server(recent_trades_error_state(status)).await;
    let mut http = HyperliquidHttpClient::new(HyperliquidEnvironment::Testnet, 5, None).unwrap();
    http.set_base_info_url(format!("http://{addr}/info"));
    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let instruments = http.request_instruments().await.unwrap();
    let instrument = instruments
        .iter()
        .find(|instrument| instrument.id() == instrument_id)
        .unwrap();
    http.cache_instrument(instrument);
    let error = http.info_recent_trades("BTC").await.unwrap_err();
    let result = http
        .request_public_trades(instrument_id, None, None, None)
        .await;

    let Error::Http {
        status: received,
        ref message,
    } = error
    else {
        panic!("Expected HTTP error, was: {error:?}");
    };

    assert_eq!(received, status.as_u16());
    assert_eq!(message, r#"{"error":"recentTrades unavailable"}"#);

    if status == StatusCode::UNPROCESSABLE_ENTITY {
        assert!(result.unwrap().is_empty());
    } else {
        assert_eq!(result.unwrap_err().to_string(), error.to_string());
    }

    #[cfg(feature = "python")]
    {
        Python::initialize();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals
                .set_item("client", Py::new(py, http).unwrap())
                .unwrap();
            globals.set_item("instrument_id", instrument_id).unwrap();
            globals.set_item("status", status.as_u16()).unwrap();
            globals
                .set_item("error_message", error.to_string())
                .unwrap();
            py.run(
                c"import asyncio

async def check():
    if status != 422:
        try:
            await client.request_public_trades(instrument_id)
        except ValueError as e:
            assert str(e) == error_message
        else:
            raise AssertionError('Expected HTTP error from public trade history')
        return

    assert await client.request_public_trades(instrument_id) == []
    try:
        await client.request_trades(instrument_id)
    except ValueError as e:
        assert str(e) == 'Hyperliquid does not provide historical market trades via HTTP API'
    else:
        raise AssertionError('Expected unsupported regular trade history')

asyncio.run(asyncio.wait_for(check(), timeout=5))",
                Some(&globals),
                None,
            )
            .unwrap();
        });
    }
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_non_perp_bails() {
    // Spot instruments do not have funding rates. The guard inside
    // `request_funding_rates` must reject them before any HTTP round-trip.
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let spot_id = InstrumentId::from("PURR-USDC-SPOT.HYPERLIQUID");
    let cmd = RequestFundingRates::new(
        spot_id,
        None,
        None,
        None,
        Some(*HYPERLIQUID_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let result = client.request_funding_rates(cmd);
    let err = result.expect_err("non-perpetual instrument must bail");
    assert!(
        err.to_string().to_lowercase().contains("perpetual"),
        "error should explain why: {err}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::all(0, None, &[(1_769_908_800_000, "0.0000125"), (1_769_912_400_000, "-0.0000081"), (1_769_916_000_000, "0.0000033")])]
#[case::exact(0, Some(1), &[(1_769_908_800_000, "0.0000125")])]
#[case::fractional(1, Some(1), &[(1_769_912_400_000, "-0.0000081")])]
#[tokio::test(flavor = "multi_thread")]
async fn test_request_funding_rates_emits_data_response_from_mock(
    #[case] start_offset_ns: i128,
    #[case] limit: Option<usize>,
    #[case] expected: &[(u64, &str)],
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    drain_initial_events(&mut rx).await;

    let perp_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let start = Timestamp::from_nanosecond(1_769_908_800_000_000_000 + start_offset_ns).unwrap();
    let end = Timestamp::from_millisecond(1_769_920_000_000).unwrap();
    let request_id = UUID4::new();

    let cmd = RequestFundingRates::new(
        perp_id,
        Some(start),
        Some(end),
        limit.and_then(NonZeroUsize::new),
        Some(*HYPERLIQUID_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );
    client.request_funding_rates(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for funding rates response")
        .expect("channel closed");

    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::FundingRates(response)) = event else {
        panic!("Expected FundingRates response, was: {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *HYPERLIQUID_CLIENT_ID);
    assert_eq!(response.instrument_id, perp_id);
    assert_eq!(response.start, Some(UnixNanos::from(start)));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert_eq!(response.data.len(), expected.len());

    for (update, &(time_ms, rate)) in response.data.iter().zip(expected) {
        let time = UnixNanos::from_millis(time_ms);
        assert_eq!(update.instrument_id, perp_id);
        assert_eq!(update.rate.to_string(), rate);
        assert_eq!(update.interval, Some(60));
        assert_eq!(update.next_funding_ns, None);
        assert_eq!(update.ts_event, time);
        assert_eq!(update.ts_init, time);
    }
}

#[rstest]
#[case::retry_exhausted(false, false)]
#[case::shutdown(true, false)]
#[case::shutdown_keeps_latest(true, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_request_funding_rates_completes_with_partial_history(
    #[case] shutdown: bool,
    #[case] latest_only: bool,
) {
    const PAGE_LEN: u64 = 500;
    const HOUR_MS: u64 = 3_600_000;
    const START_MS: u64 = 1_769_908_800_000;
    const END_MS: u64 = START_MS + PAGE_LEN * HOUR_MS;

    let samples: Vec<_> = (0..PAGE_LEN)
        .map(|i| {
            let time = START_MS + i * HOUR_MS + 7;
            let rate = Decimal::new(i64::try_from(i).unwrap() - 250, 8);
            (time, rate)
        })
        .collect();

    let history = Arc::new(InterruptedFundingHistory {
        rows: samples
            .iter()
            .map(|(time, rate)| {
                json!({"coin": "BTC", "fundingRate": rate.to_string(), "premium": "0.0", "time": time})
            })
            .collect(),
        requests: Mutex::new(Vec::new()),
        next_page_requested: tokio::sync::Notify::new(),
        next_page_release: shutdown.then(tokio::sync::Notify::new),
    });

    let addr = start_mock_server(TestServerState {
        funding_history: Some(Arc::clone(&history)),
        ..TestServerState::default()
    })
    .await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let mut client =
        HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, create_data_client_config(addr))
            .unwrap();
    client
        .http_client
        .set_info_retry_config(2, Duration::ZERO, Duration::ZERO);
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let client_id = ClientId::new("FUNDING-HISTORY");
    let request_id = UUID4::new();
    let params = Params::new([("purpose".to_owned(), json!("funding history"))].into());
    let start = (!latest_only)
        .then(|| Timestamp::from_nanosecond(i128::from(START_MS) * 1_000_000 + 1).unwrap());
    let end = Timestamp::from_nanosecond(i128::from(END_MS) * 1_000_000 + 999).unwrap();
    let limit = NonZeroUsize::new(if latest_only { 499 } else { 501 });
    let before = client.clock.get_time_ns();

    client
        .request_funding_rates(RequestFundingRates::new(
            instrument_id,
            start,
            Some(end),
            limit,
            Some(client_id),
            request_id,
            UnixNanos::from(123),
            Some(params.clone()),
        ))
        .unwrap();

    if let Some(release) = &history.next_page_release {
        tokio::time::timeout(
            Duration::from_secs(5),
            history.next_page_requested.notified(),
        )
        .await
        .expect("funding request did not reach the next page");
        client.disconnect().await.unwrap();
        release.notify_one();
    }

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("interrupted funding request must complete")
        .unwrap();

    if !shutdown {
        client.disconnect().await.unwrap();
    }

    let after = client.clock.get_time_ns();

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected request failure, was {event:?}");
    };

    let reason = if shutdown {
        "Hyperliquid funding rate request cancelled".to_owned()
    } else {
        format!(
            "funding rates request failed for {instrument_id}: HTTP error 503: funding history unavailable"
        )
    };

    assert_eq!(failure.reason, reason);
    assert_eq!(failure.request_id, request_id);

    let Some(DataResponse::FundingRates(response)) = failure.response else {
        panic!("expected partial funding history after the first page");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, start.map(UnixNanos::from));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert!((before..=after).contains(&response.ts_init));
    assert_eq!(response.params, Some(params));

    let expected = &samples[usize::from(latest_only)..];
    assert_eq!(response.data.len(), expected.len());

    for (row, &(time, rate)) in response.data.iter().zip(expected) {
        let ts = UnixNanos::from_millis(time);
        assert_eq!(
            *row,
            FundingRateUpdate::new(instrument_id, rate, Some(60), None, ts, ts)
        );
        assert_eq!(row.ts_event, ts);
        assert_eq!(row.ts_init, ts);
    }

    let requests = history.requests.lock();

    let expected_attempts = if shutdown { 1 } else { 3 };

    let request = |start_ms| {
        json!({
            "type": "fundingHistory", "coin": "BTC", "startTime": start_ms, "endTime": END_MS,
        })
    };

    assert_eq!(requests[0], request(START_MS + u64::from(!latest_only)));
    assert_eq!(
        requests[1..],
        vec![request(samples.last().unwrap().0 + 1); expected_attempts]
    );
    assert!(rx.try_recv().is_err());
}

// Reconnect must install a fresh `CancellationToken` so the new
// `spawn_ws` task does not clone a pre-cancelled token from the prior
// session and exit on the first poll. Regression for the round-2 P1
// finding in the review-fix loop.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reconnect_after_disconnect_resumes_stream() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();

    // First lifecycle: connect, then disconnect (cancels the token).
    client.connect().await.unwrap();
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
    assert!(!client.is_connected());

    // Drain any residual events from the first cycle.
    while rx.try_recv().is_ok() {}

    // Second lifecycle: the new connect must reset the token, otherwise
    // the consumption loop spawns into a cancelled future and no trades
    // ever arrive.
    client.connect().await.unwrap();
    assert!(client.is_connected());

    // Drain instrument events from the second connect.
    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let cmd = SubscribeTrades::new(
        instrument_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_trades(cmd).unwrap();

    wait_until_async(
        || {
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::Trade(_))) => break true,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
}

// `disconnect()` must abort tracked subscribe tasks: after the call
// completes, the spawned subscribe futures must not continue to surface
// data events. This pins `abort_pending_tasks()` to an observable
// behavior rather than relying on the cancellation token absorbing the
// race.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_disconnect_stops_event_flow() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");

    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    let disconnect_deadline = Duration::from_secs(5);
    tokio::time::timeout(disconnect_deadline, client.disconnect())
        .await
        .expect("disconnect must complete promptly even with pending subscribes")
        .unwrap();

    assert!(!client.is_connected());

    // Drain anything that arrived during the disconnect window, then
    // assert the stream is quiet after disconnect returned.
    while rx.try_recv().is_ok() {}

    let quiet_window = Duration::from_millis(200);
    let maybe_event = tokio::time::timeout(quiet_window, rx.recv()).await;
    assert!(
        maybe_event.is_err(),
        "no data events should arrive after disconnect, was: {maybe_event:?}",
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reset_recreates_public_trade_stream() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();
    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let data_type = public_trade_data_type(instrument_id);

    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_for_public_trade_event(&mut rx, instrument_id, data_type.clone()).await;

    client.reset().unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;
    client
        .subscribe(SubscribeCustomData::new(
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_for_public_trade_event(&mut rx, instrument_id, data_type).await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::disabled(0)]
#[case::enabled(1)]
#[tokio::test]
async fn test_connect_registers_one_instrument_refresh(#[case] minutes: u64) {
    let addr = start_mock_server(TestServerState::default()).await;
    let mut config = create_data_client_config(addr);
    config.stream_health_check_interval_secs = 0;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    config.update_instruments_interval_mins = minutes;
    let mut client = HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();
    client.connect().await.unwrap();

    assert_eq!(client.session_tasks.len(), 1 + usize::from(minutes != 0));
    client.disconnect().await.unwrap();
    assert!(client.session_tasks.is_empty());
}

async fn connect_with_refresh(client: &mut HyperliquidDataClient) {
    if client.is_connected() {
        client.connect().await.unwrap();
        return;
    }

    // Keep the refresh timer on the test clock and retain session task ownership
    let minutes = client.config.update_instruments_interval_mins;
    client.config.update_instruments_interval_mins = 0;
    client.connect().await.unwrap();
    client.config.update_instruments_interval_mins = minutes;

    if let Some(future) = client.instrument_refresh() {
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let mut future = Box::pin(future);
            let mut ready = Some(ready);
            std::future::poll_fn(move |cx| {
                let result = future.as_mut().poll(cx);

                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }

                result
            })
            .await;
        });

        client
            .session_tasks
            .spawn(async move { tasks.join_next().await.unwrap().unwrap() })
            .unwrap();
        started.await.unwrap();
    }
}

async fn advance_refresh_clock(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
    tokio::task::yield_now().await;
}

#[rstest]
#[case::l2_book(HyperliquidBookFeed::L2Book, "l2Book")]
#[case::l2(HyperliquidBookFeed::L2, "l2")]
#[tokio::test]
async fn test_data_client_reconnect_skips_expired_hip4_without_recovery_frames(
    #[case] book_feed: HyperliquidBookFeed,
    #[case] book_type: &str,
) {
    let initial = TestServerState::default();
    let replacement = TestServerState::default();
    *replacement.withhold_next_l2_book.lock().await = true;

    let sockets = Arc::new(Mutex::new(
        [initial.clone(), replacement.clone()].into_iter(),
    ));

    let router = create_test_router(initial.clone()).route(
        "/ws-reconnect",
        axum::routing::get(move |upgrade: WebSocketUpgrade| {
            let state = sockets.lock().next().expect("unexpected additional socket");
            async move { upgrade.on_upgrade(move |socket| handle_ws_socket(socket, state)) }
        }),
    );

    let addr = serve_test_router(router).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.base_url_ws = Some(format!("ws://{addr}/ws-reconnect"));
    config.book_feed = book_feed;
    config.stale_stream_receive_timeout_secs = 1;
    config.stream_health_check_interval_secs = 1;
    config.stale_stream_warning_cooldown_secs = 60;
    config.stale_stream_recovery_enabled = true;
    config.stale_stream_recovery_cooldown_secs = 1;
    config.stale_stream_max_targeted_resubscribes = u32::MAX;
    config.book_snapshot_timeout_secs = 1;

    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| HyperliquidDataClient::new(*HYPERLIQUID_CLIENT_ID, config))
        .unwrap();
    client.connect().await.unwrap();
    drain_initial_events(&mut rx).await;

    let live_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    let expired_id = InstrumentId::from("99999-YES-OUTCOME.HYPERLIQUID");
    let expired_coin = "#999990";
    let expired_outcome = BinaryOption::builder()
        .instrument_id(expired_id)
        .raw_symbol(Symbol::from(expired_coin))
        .asset_class(AssetClass::Alternative)
        .currency(Currency::USDC())
        .activation_ns(UnixNanos::from(1_000_000_000))
        .expiration_ns(UnixNanos::from(1_600_000_000_000_000_000))
        .price_precision(5)
        .size_precision(0)
        .price_increment(Price::from("0.00001"))
        .size_increment(Quantity::from("1"))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    client
        .ws_client
        .cache_instrument(InstrumentAny::BinaryOption(expired_outcome));

    client
        .subscribe_book_deltas(book_deltas_subscription(live_id))
        .unwrap();
    client
        .subscribe_quotes(quotes_subscription(live_id))
        .unwrap();
    wait_for_book_deltas(&mut rx).await;

    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            expired_id,
            BookType::L2_MBP,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();
    wait_for_frames(&initial.subscriptions, book_type, expired_coin, 1).await;

    if book_feed == HyperliquidBookFeed::L2 {
        recv_compact_depth_only(&mut rx, expired_id).await;
    }

    // Deltas reopen the stream that depth holds, so a second frame shows both uses registered
    client
        .subscribe_book_deltas(book_deltas_subscription(expired_id))
        .unwrap();
    client
        .subscribe_quotes(quotes_subscription(expired_id))
        .unwrap();
    client
        .subscribe_trades(SubscribeTrades::new(
            expired_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            expired_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_for_frames(&initial.subscriptions, book_type, expired_coin, 2).await;
    wait_for_frames(&initial.subscriptions, "bbo", expired_coin, 1).await;
    wait_for_frames(&initial.subscriptions, "trades", expired_coin, 1).await;
    wait_for_frames(&initial.subscriptions, "activeAssetCtx", expired_coin, 1).await;
    assert!(
        client
            .stream_health
            .lock()
            .streams
            .contains_key(&(MarketDataChannel::Quote, expired_id))
    );

    let handle = registry
        .handle(
            *HYPERLIQUID_CLIENT_ID,
            Ustr::from("hyperliquid-data-streams"),
        )
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_for_frames(&replacement.unsubscriptions, book_type, "BTC", 1).await;
    wait_for_frames(&replacement.subscriptions, book_type, "BTC", 2).await;
    wait_for_frames(&replacement.unsubscriptions, "bbo", "BTC", 1).await;
    wait_until_async(
        || async {
            !client
                .stream_health
                .lock()
                .streams
                .contains_key(&(MarketDataChannel::Quote, expired_id))
        },
        Duration::from_secs(5),
    )
    .await;

    let mut tracked_books = Vec::new();
    client.book_sync.retain(|instrument_id| {
        tracked_books.push(*instrument_id);
        true
    });
    let tracked_streams: AHashSet<_> = client
        .stream_health
        .lock()
        .streams
        .keys()
        .copied()
        .collect();

    unsubscribe_book_deltas(&mut client, expired_id);
    client
        .unsubscribe_book_depth(&UnsubscribeBookDepth::new(
            expired_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    unsubscribe_quotes(&mut client, expired_id);

    wait_until_async(
        || async { client.pending_tasks.all_finished() },
        Duration::from_secs(5),
    )
    .await;
    // The live trade subscription follows the completed unsubscribe tasks on the same socket.
    client.ws_client.subscribe_trades(live_id).await.unwrap();
    wait_for_frames(&replacement.subscriptions, "trades", "BTC", 1).await;

    let skipped_subscriptions = frames_for(&replacement.subscriptions, expired_coin).await;
    let skipped_unsubscriptions = frames_for(&replacement.unsubscriptions, expired_coin).await;

    // A later subscription reaches the venue and can be torn down again
    client
        .subscribe_book_deltas(book_deltas_subscription(expired_id))
        .unwrap();
    client
        .subscribe_quotes(quotes_subscription(expired_id))
        .unwrap();
    // Other uses of streams still held at the reconnect also reopen them
    client
        .ws_client
        .subscribe_public_trades(expired_id)
        .await
        .unwrap();
    client
        .ws_client
        .subscribe_index_prices(expired_id)
        .await
        .unwrap();
    wait_for_frames(&replacement.subscriptions, book_type, expired_coin, 1).await;
    wait_for_frames(&replacement.subscriptions, "bbo", expired_coin, 1).await;
    wait_for_frames(&replacement.subscriptions, "trades", expired_coin, 1).await;
    wait_for_frames(
        &replacement.subscriptions,
        "activeAssetCtx",
        expired_coin,
        1,
    )
    .await;
    unsubscribe_book_deltas(&mut client, expired_id);
    unsubscribe_quotes(&mut client, expired_id);
    wait_for_frames(&replacement.unsubscriptions, book_type, expired_coin, 1).await;
    wait_for_frames(&replacement.unsubscriptions, "bbo", expired_coin, 1).await;

    assert_eq!(tracked_books, vec![live_id]);
    assert_eq!(
        tracked_streams,
        AHashSet::from_iter([
            (MarketDataChannel::Deltas, live_id),
            (MarketDataChannel::Quote, live_id),
        ])
    );
    assert_eq!(skipped_subscriptions, Vec::<Value>::new());
    assert_eq!(skipped_unsubscriptions, Vec::<Value>::new());
    client.disconnect().await.unwrap();
}

fn quotes_subscription(instrument_id: InstrumentId) -> SubscribeQuotes {
    SubscribeQuotes::new(
        instrument_id,
        Some(*HYPERLIQUID_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_book_deltas(client: &mut HyperliquidDataClient, instrument_id: InstrumentId) {
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
}

fn unsubscribe_quotes(client: &mut HyperliquidDataClient, instrument_id: InstrumentId) {
    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            instrument_id,
            Some(*HYPERLIQUID_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
}

async fn frames_for(frames: &tokio::sync::Mutex<Vec<Value>>, coin: &str) -> Vec<Value> {
    let frames = frames.lock().await;
    frames
        .iter()
        .filter(|frame| frame["coin"] == coin || frame["c"] == coin)
        .cloned()
        .collect()
}

async fn wait_for_frames(
    frames: &tokio::sync::Mutex<Vec<Value>>,
    channel: &str,
    coin: &str,
    count: usize,
) {
    wait_until_async(
        || async {
            let frames = frames_for(frames, coin).await;
            frames
                .iter()
                .filter(|frame| frame["type"] == channel)
                .count()
                >= count
        },
        Duration::from_secs(10),
    )
    .await;
}
