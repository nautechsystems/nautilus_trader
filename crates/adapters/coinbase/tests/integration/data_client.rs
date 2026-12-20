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

//! Integration tests for the Coinbase data client.

use std::{
    net::SocketAddr,
    num::NonZeroUsize,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        Path, Query, RawQuery, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::{IntoResponse, Json, Response},
    routing::get,
};
use futures_util::StreamExt;
use jiff::Timestamp;
use nautilus_coinbase::{
    CoinbaseDataClient, CoinbaseDataClientConfig,
    common::consts::{COINBASE_CLIENT_ID, COINBASE_VENUE},
};
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_data_event_sender, replace_system_event_sender},
    messages::{
        DataEvent, DataResponse, SystemEvent,
        data::{
            RequestBars, RequestBookSnapshot, RequestInstrument, RequestInstruments, RequestTrades,
            SubscribeBars, SubscribeBookDeltas, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeInstrumentStatus, SubscribeQuotes, SubscribeTrades, SubscriptionError,
            UnsubscribeFundingRates, UnsubscribeIndexPrices, UnsubscribeInstrument,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{BarType, Data},
    enums::BookType,
    identifiers::{ClientId, InstrumentId},
};
use rstest::rstest;
use serde::Deserialize;
use serde_json::{Value, json};
use ustr::Ustr;

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn load_json_str(filename: &str) -> String {
    std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"))
}

#[derive(Clone)]
struct TestServerState {
    book_failures: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    // Counts single-product GETs so derivatives-poll tests can assert that
    // the REST path is reached at least once per poll tick.
    product_hits: Arc<AtomicUsize>,
    product_requests: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    // When true, `handle_product` blocks on `product_release` before replying
    // so concurrency tests can deterministically hold a REST call "in flight"
    // while they fire unsubscribe commands. Each successful `add_permits(1)`
    // on the semaphore releases exactly one stalled handler.
    product_stall_enabled: Arc<AtomicBool>,
    product_release: Arc<tokio::sync::Semaphore>,
    candle_requests: Option<tokio::sync::mpsc::UnboundedSender<(String, String)>>,
    trade_requests: Option<tokio::sync::mpsc::UnboundedSender<(String, String)>>,
    send_candles_before_ticker: bool,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            book_failures: None,
            product_hits: Arc::default(),
            product_requests: None,
            product_stall_enabled: Arc::default(),
            product_release: Arc::new(tokio::sync::Semaphore::new(0)),
            candle_requests: None,
            trade_requests: None,
            send_candles_before_ticker: false,
        }
    }
}

#[derive(Deserialize)]
struct ProductBookQuery {
    #[allow(dead_code)]
    product_id: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
struct CandlesQuery {
    granularity: String,
}

async fn handle_products(State(_state): State<TestServerState>) -> impl IntoResponse {
    let products = load_json("http_products.json");
    Json(products)
}

async fn handle_product(
    State(state): State<TestServerState>,
    axum::extract::Path(product_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    state.product_hits.fetch_add(1, Ordering::SeqCst);

    if let Some(requests) = &state.product_requests {
        let _ = requests.send(());
    }

    if state.product_stall_enabled.load(Ordering::SeqCst) {
        // Block until the test adds a permit. `forget` keeps the permit
        // count at its released value so each `add_permits(1)` releases
        // exactly one stalled handler.
        if let Ok(permit) = state.product_release.clone().acquire_owned().await {
            permit.forget();
        }
    }

    if product_id == "BTC-USD" {
        let product = load_json("http_product.json");
        Json(product)
    } else if product_id == "BIP-20DEC30-CDE" {
        // Return a perpetual payload with the derivatives fields the poll
        // manager reads. The shared future fixture has two products and
        // doesn't populate funding fields on the PERP row, so splice in
        // explicit values the tests assert against.
        let payload = load_json("http_products_future.json");
        let mut product = payload["products"][0].clone();
        if let Some(details) = product.get_mut("future_product_details") {
            details["index_price"] = json!("79190.103206");
            details["funding_rate"] = json!("0.000004");
            details["funding_time"] = json!("2026-04-22T15:00:00Z");
            details["funding_interval"] = json!("3600s");
        }
        Json(product)
    } else {
        Json(json!({"error": "not found"}))
    }
}

async fn handle_candles(
    State(state): State<TestServerState>,
    Path(product_id): Path<String>,
    Query(query): Query<CandlesQuery>,
) -> impl IntoResponse {
    if let Some(tx) = state.candle_requests {
        tx.send((product_id, query.granularity)).unwrap();
    }

    let candles = load_json("http_candles.json");
    Json(candles)
}

async fn handle_ticker(
    State(state): State<TestServerState>,
    Path(product_id): Path<String>,
    RawQuery(query): RawQuery,
) -> impl IntoResponse {
    if let Some(tx) = state.trade_requests {
        tx.send((product_id, query.unwrap())).unwrap();
    }

    let mut ticker = load_json("http_ticker.json");
    let trades = ticker["trades"].as_array_mut().unwrap();
    let mut invalid_trade = trades[1].clone();
    invalid_trade["time"] = json!("invalid timestamp");
    trades.push(invalid_trade);
    Json(ticker)
}

async fn handle_product_book(
    State(state): State<TestServerState>,
    Query(query): Query<ProductBookQuery>,
) -> axum::response::Response {
    if let Some(failures) = &state.book_failures {
        let _ = failures.send(());
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "unavailable"})),
        )
            .into_response();
    }

    let mut book = load_json("http_product_book.json");

    if let Some(limit) = query.limit {
        let limit = limit as usize;

        if let Some(pb) = book.get_mut("pricebook") {
            if let Some(bids) = pb.get_mut("bids").and_then(|v| v.as_array_mut()) {
                bids.truncate(limit);
            }

            if let Some(asks) = pb.get_mut("asks").and_then(|v| v.as_array_mut()) {
                asks.truncate(limit);
            }
        }
    }

    Json(book).into_response()
}

async fn handle_best_bid_ask(State(_state): State<TestServerState>) -> impl IntoResponse {
    Json(json!({
        "pricebooks": [{
            "product_id": "BTC-USD",
            "bids": [{"price": "68923.66", "size": "0.17189468"}],
            "asks": [{"price": "68923.67", "size": "0.16987193"}],
            "time": "2026-04-07T00:28:59.662782Z"
        }]
    }))
}

async fn handle_health() -> impl IntoResponse {
    axum::http::StatusCode::OK
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws_socket(socket, state.send_candles_before_ticker))
}

async fn handle_ws_socket(mut socket: WebSocket, send_candles_before_ticker: bool) {
    while let Some(Ok(message)) = socket.next().await {
        let result = match message {
            Message::Text(text) => match serde_json::from_str::<Value>(&text) {
                Ok(payload) if payload["type"] == "subscribe" => {
                    send_subscription_data(&mut socket, &payload, send_candles_before_ticker).await
                }
                _ => continue,
            },
            Message::Ping(data) => socket.send(Message::Pong(data)).await,
            Message::Close(_) => break,
            _ => continue,
        };

        if result.is_err() {
            break;
        }
    }
}

async fn send_subscription_data(
    socket: &mut WebSocket,
    payload: &Value,
    send_candles_before_ticker: bool,
) -> Result<(), axum::Error> {
    let channel = payload["channel"].as_str().unwrap_or("");
    if send_candles_before_ticker && channel == "ticker" {
        socket
            .send(Message::Text(load_json_str("ws_candles.json").into()))
            .await?;
    }

    let data_msg = match channel {
        "market_trades" => load_json_str("ws_market_trades.json"),
        "ticker" => load_json_str("ws_ticker.json"),
        "level2" => load_json_str("ws_l2_data_snapshot.json"),
        "candles" => load_json_str("ws_candles.json"),
        "status" if payload["product_ids"] == json!(["BTC-USD"]) => json!({
            "channel": "status",
            "client_id": "",
            "timestamp": "2026-04-07T00:28:32.643779Z",
            "sequence_num": 0,
            "events": [{
                "type": "snapshot",
                "products": [{
                    "product_type": "SPOT",
                    "id": "BTC-USD",
                    "base_currency": "BTC",
                    "quote_currency": "USD",
                    "base_increment": "0.00000001",
                    "quote_increment": "0.01",
                    "display_name": "BTC/USD",
                    "status": "online",
                    "status_message": "",
                    "min_market_funds": "1"
                }]
            }]
        })
        .to_string(),
        "status" => json!({
            "type": "error",
            "message": "authentication failure"
        })
        .to_string(),
        _ => json!({"channel": channel}).to_string(),
    };

    socket.send(Message::Text(data_msg.into())).await
}

const API_PREFIX: &str = "/api/v3/brokerage";

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route(
            &format!("{API_PREFIX}/market/products"),
            get(handle_products),
        )
        .route(
            &format!("{API_PREFIX}/market/products/{{product_id}}"),
            get(handle_product),
        )
        .route(
            &format!("{API_PREFIX}/market/products/{{product_id}}/candles"),
            get(handle_candles),
        )
        .route(
            &format!("{API_PREFIX}/market/products/{{product_id}}/ticker"),
            get(handle_ticker),
        )
        .route(
            &format!("{API_PREFIX}/market/product_book"),
            get(handle_product_book),
        )
        .route(
            &format!("{API_PREFIX}/best_bid_ask"),
            get(handle_best_bid_ask),
        )
        .route("/health", get(handle_health))
        .route("/ws", get(handle_ws_upgrade))
        .with_state(state)
}

async fn start_mock_server(state: TestServerState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let router = create_test_router(state);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(5),
    )
    .await;

    addr
}

fn create_data_client_config(addr: SocketAddr) -> CoinbaseDataClientConfig {
    CoinbaseDataClientConfig {
        base_url_rest: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        ..CoinbaseDataClientConfig::default()
    }
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_disconnect() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let config = create_data_client_config(addr);
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config))
        .unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("coinbase-data-streams");
    let handle = registry.handle(*COINBASE_CLIENT_ID, endpoint).unwrap();

    assert!(client.is_connected());
    assert_eq!(change.client_id, *COINBASE_CLIENT_ID);
    assert_eq!(change.venue, Some(*COINBASE_VENUE));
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

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*COINBASE_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_is_idempotent() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_instruments_on_connect() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let mut instrument_count = 0;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Instrument(_))) {
            instrument_count += 1;
        }
    }

    assert!(
        instrument_count > 0,
        "Expected instrument events on connect"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_reset_clears_state() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();

    client.reset().unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.reset().unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_trades() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let cmd = SubscribeTrades::new(
        instrument_id,
        Some(*COINBASE_CLIENT_ID),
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

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_quotes() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*COINBASE_CLIENT_ID),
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
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_book_deltas() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );
    client.subscribe_book_deltas(cmd).unwrap();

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
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instruments() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let request = RequestInstruments::new(
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        Some(*COINBASE_VENUE),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_instruments(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for instruments response")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Response(DataResponse::Instruments(_))),
        "Expected Instruments response, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instrument() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_instrument(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for instrument response")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Response(DataResponse::Instrument(_))),
        "Expected Instrument response, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let request = RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*COINBASE_CLIENT_ID),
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
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let request = RequestBookSnapshot::new(
        instrument_id,
        Some(NonZeroUsize::new(2).unwrap()),
        Some(*COINBASE_CLIENT_ID),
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
#[case("1-HOUR", "ONE_HOUR")]
#[case("4-HOUR", "FOUR_HOUR")]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_bars(#[case] interval: &str, #[case] granularity: &str) {
    let (candle_tx, mut candle_rx) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        candle_requests: Some(candle_tx),
        ..TestServerState::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let bar_type = BarType::from(format!("BTC-USD.COINBASE-{interval}-LAST-EXTERNAL").as_str());

    let request = RequestBars::new(
        bar_type,
        None,
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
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
            let bars: Vec<_> = bars_response
                .data
                .iter()
                .map(|bar| (bar.bar_type, bar.ts_event))
                .collect();
            assert_eq!(
                bars,
                [
                    (bar_type, UnixNanos::from(1_712_188_800_000_000_000)),
                    (bar_type, UnixNanos::from(1_712_192_400_000_000_000)),
                ],
            );
        }
        other => panic!("Expected Bars response, was: {other:?}"),
    }

    assert_eq!(
        candle_rx.try_recv().unwrap(),
        ("BTC-USD".to_owned(), granularity.to_owned()),
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::latest(None, None, None, "limit=100", 0..3)]
#[case::start_only(Some("2026-04-07T00:28:58.300000Z"), None, Some(7), "limit=7&start=1775521738", 2..3)]
#[case::end_only(None, Some("2026-04-07T00:28:58.250358Z"), Some(7), "limit=7&end=1775521739", 0..2)]
#[case::same_second(
    Some("2026-04-07T00:28:58.250358Z"),
    Some("2026-04-07T00:28:58.400000Z"),
    Some(7),
    "limit=7&start=1775521738&end=1775521739",
    1..2
)]
#[case::whole_seconds(
    Some("2026-04-07T00:28:57Z"),
    Some("2026-04-07T00:28:58Z"),
    Some(7),
    "limit=7&start=1775521737&end=1775521738",
    0..1
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_trades(
    #[case] start: Option<&str>,
    #[case] end: Option<&str>,
    #[case] limit: Option<usize>,
    #[case] query: &str,
    #[case] expected: Range<usize>,
) {
    let (trade_tx, mut trade_rx) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        trade_requests: Some(trade_tx),
        ..TestServerState::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let client_id = ClientId::from("TRADE-REQUEST");
    let request_id = UUID4::new();
    let start = start.map(|ts| ts.parse::<Timestamp>().unwrap());
    let end = end.map(|ts| ts.parse::<Timestamp>().unwrap());
    let params = Params::new([("source".to_owned(), json!("request_trades"))].into());
    let request_ts = get_atomic_clock_realtime().get_time_ns();

    let request = RequestTrades::new(
        instrument_id,
        start,
        end,
        limit.map(|n| NonZeroUsize::new(n).unwrap()),
        Some(client_id),
        request_id,
        request_ts,
        Some(params.clone()),
    );
    client.request_trades(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for trades response")
        .expect("channel closed");

    let DataEvent::Response(mut response) = event else {
        panic!("Expected Trades response, was: {event:?}");
    };

    let DataResponse::Trades(trades_response) = &response else {
        panic!("Expected Trades response, was: {response:?}");
    };

    let trades: Vec<_> = trades_response
        .data
        .iter()
        .map(|trade| (trade.trade_id.as_str(), trade.ts_event.as_u64()))
        .collect();

    let ordered_trades = [
        ("995098661", 1_775_521_737_296_283_000),
        ("995098662", 1_775_521_738_250_358_000),
        ("995098663", 1_775_521_738_544_778_000),
    ];

    let expected_trades = &ordered_trades[expected];

    assert_eq!(
        trade_rx.try_recv().unwrap(),
        ("BTC-USD".into(), query.into())
    );
    assert_eq!(trades_response.correlation_id, request_id);
    assert_eq!(trades_response.client_id, client_id);
    assert_eq!(trades_response.instrument_ids, [instrument_id]);
    assert_eq!(trades_response.start, start.map(UnixNanos::from));
    assert_eq!(trades_response.end, end.map(UnixNanos::from));
    assert_eq!(trades_response.params, Some(params));
    assert_eq!(trades, expected_trades);
    assert!(trades_response.ts_init >= request_ts);

    let receipt_window = request_ts..=trades_response.ts_init;

    for trade in trades_response.data.iter() {
        if start.is_some() || end.is_some() {
            assert_eq!(trade.ts_init, trade.ts_event);
        } else {
            assert!(
                receipt_window.contains(&trade.ts_init),
                "expected receipt timestamp, was {}",
                trade.ts_init
            );
        }
    }

    response.trim_to_bounds();
    assert_eq!(response.record_count(), Some(expected_trades.len()));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_unsubscribe_instrument_is_noop() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let cmd = UnsubscribeInstrument::new(
        InstrumentId::from("BTC-USD.COINBASE"),
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client
        .unsubscribe_instrument(&cmd)
        .expect("unsubscribe_instrument should be a no-op Ok");

    assert!(
        rx.try_recv().is_err(),
        "unsubscribe_instrument should not emit any data events"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_bars() {
    let state = TestServerState {
        send_candles_before_ticker: true,
        ..TestServerState::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let bar_type = BarType::from("BTC-USD.COINBASE-5-MINUTE-LAST-EXTERNAL");
    let unsupported = BarType::from("BTC-USD.COINBASE-1-MINUTE-LAST-EXTERNAL");

    let cmd = SubscribeBars::new(
        [unsupported, bar_type],
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let e = client
        .subscribe_bars(cmd.with_bar_types(unsupported))
        .unwrap_err()
        .downcast::<SubscriptionError>()
        .unwrap();
    assert_eq!(e.bar_types_accepted, []);

    client.disconnect().await.unwrap();
    client.connect().await.unwrap();
    client
        .subscribe_quotes(SubscribeQuotes::new(
            bar_type.instrument_id(),
            Some(*COINBASE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    // The mock sends a candle before the quote to expose any retained bar registration
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("data channel closed") {
                DataEvent::Data(Data::Bar(bar)) => panic!("Received unrequested bar: {bar:?}"),
                DataEvent::Data(Data::Quote(_)) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("timeout waiting for quote after unsolicited candle");

    let e = client
        .subscribe_bars(cmd)
        .unwrap_err()
        .downcast::<SubscriptionError>()
        .unwrap();
    assert_eq!(e.bar_types_accepted, [bar_type]);

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for bar")
        .expect("data channel closed");

    match event {
        DataEvent::Data(Data::Bar(bar)) => assert_eq!(bar.bar_type, bar_type),
        other => panic!("Expected Bar event, was: {other:?}"),
    }

    client.disconnect().await.unwrap();
}

// Data-client historical requests spawn outside the cancellation token, so
// they must not retry. Force 503s and assert exactly one attempt.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot_does_not_retry_on_failure() {
    let (book_failures, mut failures) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        book_failures: Some(book_failures),
        ..TestServerState::default()
    };

    let addr = start_mock_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let request = RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*COINBASE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_book_snapshot(request).unwrap();

    tokio::time::timeout(Duration::from_secs(5), failures.recv())
        .await
        .expect("timeout waiting for the first book request")
        .expect("book request channel closed");
    tokio::time::timeout(Duration::from_millis(500), failures.recv())
        .await
        .expect_err("data-client historical requests must not retry");

    client.disconnect().await.unwrap();
}

// Build the deriv-poll subscribe/unsubscribe commands for the
// lifecycle tests below. Keeps the individual tests readable.
fn subscribe_index_cmd(instrument_id: InstrumentId) -> SubscribeIndexPrices {
    SubscribeIndexPrices::new(
        instrument_id,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn subscribe_funding_cmd(instrument_id: InstrumentId) -> SubscribeFundingRates {
    SubscribeFundingRates::new(
        instrument_id,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_index_cmd(instrument_id: InstrumentId) -> UnsubscribeIndexPrices {
    UnsubscribeIndexPrices::new(
        instrument_id,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_funding_cmd(instrument_id: InstrumentId) -> UnsubscribeFundingRates {
    UnsubscribeFundingRates::new(
        instrument_id,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

const DERIV_POLL_INTERVAL_SECS: u64 = 1;

fn create_deriv_data_client_config(addr: SocketAddr) -> CoinbaseDataClientConfig {
    CoinbaseDataClientConfig {
        base_url_rest: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        derivatives_poll_interval_secs: DERIV_POLL_INTERVAL_SECS,
        ..CoinbaseDataClientConfig::default()
    }
}

async fn start_stalled_poll_server() -> (
    SocketAddr,
    Arc<tokio::sync::Semaphore>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    let (product_requests, requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        product_requests: Some(product_requests),
        ..TestServerState::default()
    };

    state.product_stall_enabled.store(true, Ordering::SeqCst);
    let release = state.product_release.clone();
    let addr = start_mock_server(state).await;
    (addr, release, requests)
}

async fn expect_poll_request(requests: &mut tokio::sync::mpsc::UnboundedReceiver<()>) {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("timeout waiting for derivatives poll request")
        .expect("product request channel closed");
}

async fn assert_poll_stops(requests: &mut tokio::sync::mpsc::UnboundedReceiver<()>, message: &str) {
    let window = Duration::from_secs(DERIV_POLL_INTERVAL_SECS) + Duration::from_millis(500);
    tokio::time::timeout(window, requests.recv())
        .await
        .expect_err(message);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_index_and_funding_emits_both_kinds() {
    let (addr, release, mut requests) = start_stalled_poll_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_deriv_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
    client
        .subscribe_index_prices(subscribe_index_cmd(instrument_id))
        .unwrap();
    client
        .subscribe_funding_rates(subscribe_funding_cmd(instrument_id))
        .unwrap();

    let (ip, fr) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut index = None;
        let mut funding = None;

        loop {
            tokio::select! {
                request = requests.recv() => {
                    request.expect("product request channel closed");
                    release.add_permits(1);
                }
                event = rx.recv() => match event.expect("data channel closed") {
                    DataEvent::Data(Data::IndexPrice(ip)) => index = Some(ip),
                    DataEvent::Data(Data::FundingRate(fr)) => funding = Some(fr),
                    _ => {}
                }
            }

            if let (Some(ip), Some(fr)) = (index, funding) {
                break (ip, fr);
            }
        }
    })
    .await
    .expect("timeout waiting for index price and funding rate");

    assert_eq!(ip.instrument_id, instrument_id);
    assert_eq!(
        ip.value.as_decimal().to_string(),
        "79190.103206",
        "index price preserved at full precision"
    );

    assert_eq!(fr.instrument_id, instrument_id);
    assert_eq!(fr.rate.to_string(), "0.000004");
    assert_eq!(fr.interval, Some(60));
    assert_eq!(
        fr.next_funding_ns,
        Some(UnixNanos::from("2026-04-22T15:00:00Z"))
    );

    // Park the next request so the watch starts with a known in-flight poll
    expect_poll_request(&mut requests).await;
    client
        .unsubscribe_index_prices(&unsubscribe_index_cmd(instrument_id))
        .unwrap();
    client
        .unsubscribe_funding_rates(&unsubscribe_funding_cmd(instrument_id))
        .unwrap();

    release.add_permits(1);
    assert_poll_stops(
        &mut requests,
        "poll must stop hitting the REST endpoint after last unsubscribe",
    )
    .await;

    client.disconnect().await.unwrap();
}

// Lifecycle regression: disconnect() must stop poll tasks but preserve
// the subscription set, and a subsequent connect() must resume emissions.
// The data engine's adapter suppresses duplicate subscribe commands, so
// any silent drop of the state here would leave the stream dark.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reconnect_resumes_derivatives_polls() {
    use nautilus_model::data::Data;

    let state = TestServerState::default();
    let product_hits = state.product_hits.clone();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut config = create_deriv_data_client_config(addr);

    // Short interval so the resumed poll retries within the wait window;
    // with no REST retries a single failed immediate poll would otherwise
    // stall a full interval.
    config.derivatives_poll_interval_secs = 1;
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
    client
        .subscribe_index_prices(subscribe_index_cmd(instrument_id))
        .unwrap();

    // Wait for the first index update so we know the initial subscribe is
    // fully live before toggling the connection.
    wait_until_async(
        || {
            let mut seen = false;

            while let Ok(evt) = rx.try_recv() {
                if matches!(evt, DataEvent::Data(Data::IndexPrice(_))) {
                    seen = true;
                }
            }
            async move { seen }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let reconnect_baseline_hits = product_hits.load(Ordering::SeqCst);
    client.connect().await.unwrap();

    let mut resumed = false;
    wait_until_async(
        || {
            while let Ok(evt) = rx.try_recv() {
                if matches!(evt, DataEvent::Data(Data::IndexPrice(_))) {
                    resumed = true;
                }
            }
            let done = resumed && product_hits.load(Ordering::SeqCst) > reconnect_baseline_hits;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(
        resumed,
        "index-price poll must resume after disconnect + connect"
    );

    client.disconnect().await.unwrap();
}

// `stop()` must shut down the derivatives poll alongside the rest of the
// client so no REST calls continue after the stop signal.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_stop_halts_derivatives_poll() {
    let (addr, release, mut requests) = start_stalled_poll_server().await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_deriv_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
    client
        .subscribe_index_prices(subscribe_index_cmd(instrument_id))
        .unwrap();

    expect_poll_request(&mut requests).await;
    client.stop().unwrap();
    release.add_permits(1);
    assert_poll_stops(&mut requests, "stop() must halt derivatives polling").await;

    client.disconnect().await.unwrap();
}

// Concurrency fix regression: when a REST poll is in flight and the caller
// unsubscribes one of two active kinds, the post-await flag recheck must
// mask the dropped kind so only the remaining one emits. Pre-fix, the
// task re-entered emit_deriv_updates with the flags it read before the
// HTTP await started and still published both events.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_unsubscribe_during_inflight_poll_masks_dropped_kind() {
    use nautilus_model::data::Data;

    let state = TestServerState::default();
    let product_stall_enabled = state.product_stall_enabled.clone();
    let product_release = state.product_release.clone();
    let product_hits = state.product_hits.clone();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_deriv_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
    client
        .subscribe_index_prices(subscribe_index_cmd(instrument_id))
        .unwrap();
    client
        .subscribe_funding_rates(subscribe_funding_cmd(instrument_id))
        .unwrap();

    // Let the initial baseline poll drain through (stall is off here).
    wait_until_async(
        || {
            let mut saw_index = false;
            let mut saw_funding = false;

            while let Ok(evt) = rx.try_recv() {
                match evt {
                    DataEvent::Data(Data::IndexPrice(_)) => saw_index = true,
                    DataEvent::Data(Data::FundingRate(_)) => saw_funding = true,
                    _ => {}
                }
            }
            let done = saw_index && saw_funding;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    // Turn on the stall and wait for the next poll tick to get parked
    // inside handle_product. product_hits crossing its current value
    // signals the REST call has started and is blocking.
    let baseline_hits = product_hits.load(Ordering::SeqCst);
    product_stall_enabled.store(true, Ordering::SeqCst);
    wait_until_async(
        || {
            let done = product_hits.load(Ordering::SeqCst) > baseline_hits;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    // The poll is now blocked inside request_raw_product. Unsubscribe
    // index; the funding subscription stays active so the task should
    // survive and only emit a funding update on this tick.
    client
        .unsubscribe_index_prices(&unsubscribe_index_cmd(instrument_id))
        .unwrap();

    // Release the stalled REST response.
    product_release.add_permits(1);

    // Expect a FundingRateUpdate from the released response; must never
    // see an IndexPriceUpdate because the recheck should have masked it.
    let mut saw_funding = false;
    let mut saw_index_after_unsubscribe = false;
    wait_until_async(
        || {
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    DataEvent::Data(Data::FundingRate(_)) => saw_funding = true,
                    DataEvent::Data(Data::IndexPrice(_)) => {
                        saw_index_after_unsubscribe = true;
                    }
                    _ => {}
                }
            }
            async move { saw_funding }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(saw_funding, "funding must emit after the stall releases");
    assert!(
        !saw_index_after_unsubscribe,
        "post-await recheck must mask the kind that was unsubscribed mid-poll"
    );

    // Turn stall off so disconnect can complete promptly.
    product_stall_enabled.store(false, Ordering::SeqCst);
    client.disconnect().await.unwrap();
}

// Concurrency fix regression: when the last remaining kind is
// unsubscribed while a poll is in flight, the task must exit cleanly via
// the `None` match on the post-await lookup (entry removed) and emit
// nothing. The inner select! also lets the cancel preempt, so either
// path is acceptable: the assertion is behavioral (no event, task
// gone) rather than path-specific.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_unsubscribe_last_kind_during_inflight_poll_emits_nothing() {
    let (addr, release, mut requests) = start_stalled_poll_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_deriv_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
    client
        .subscribe_index_prices(subscribe_index_cmd(instrument_id))
        .unwrap();

    expect_poll_request(&mut requests).await;
    release.add_permits(1);

    let first_index_price = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::IndexPrice(ip)) =
                rx.recv().await.expect("data channel closed")
            {
                break ip;
            }
        }
    })
    .await
    .expect("timeout waiting for the first index price");

    assert_eq!(first_index_price.instrument_id, instrument_id);

    expect_poll_request(&mut requests).await;
    client
        .unsubscribe_index_prices(&unsubscribe_index_cmd(instrument_id))
        .unwrap();

    release.add_permits(1);
    tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            let event = rx.recv().await.expect("data channel closed");
            if matches!(
                event,
                DataEvent::Data(Data::IndexPrice(_) | Data::FundingRate(_))
            ) {
                break event;
            }
        }
    })
    .await
    .expect_err("no event may be emitted for an instrument whose last flag was dropped mid-poll");

    client.disconnect().await.unwrap();
}

// Coinbase rewrites aliased products to their canonical id on the wire, so a
// caller that subscribed to `BTC-USDC.COINBASE` must still receive status
// events even though the venue's `status` channel reports `BTC-USD`. This
// test exercises the alias resolution wired into `subscribe_instrument_status`
// + `register_subscription_alias` end-to-end; a regression that drops either
// would either time out or surface the canonical-id event.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_instrument_status_rekeys_aliased_product() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    // Drain the instrument-emit events from connect bootstrap.
    while rx.try_recv().is_ok() {}

    let alias_id = InstrumentId::from("BTC-USDC.COINBASE");
    let cmd = SubscribeInstrumentStatus::new(
        alias_id,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_instrument_status(cmd).unwrap();

    let received = Arc::new(parking_lot::Mutex::new(None));
    let received_clone = Arc::clone(&received);

    wait_until_async(
        move || {
            let received = Arc::clone(&received_clone);
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::InstrumentStatus(status))) => {
                        *received.lock() = Some(status);
                        break true;
                    }
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    let status = received
        .lock()
        .take()
        .expect("InstrumentStatus must be emitted for the alias side");
    assert_eq!(
        status.instrument_id, alias_id,
        "venue reports canonical BTC-USD; event must be re-keyed to the subscribed alias",
    );

    client.disconnect().await.unwrap();
}
