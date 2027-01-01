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

//! Integration tests for the Coinbase data client.

use std::{
    cell::{Cell, RefCell},
    io::ErrorKind,
    net::SocketAddr,
    num::NonZeroUsize,
    ops::Range,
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
    CoinbaseDataClient, CoinbaseDataClientConfig, CoinbaseDataClientFactory,
    common::{
        consts::{COINBASE_CLIENT_ID, COINBASE_VENUE},
        enums::CoinbaseWsChannel,
    },
    http::{models::ProductsResponse, parse::parse_instrument},
    websocket::{client::CoinbaseWebSocketClient, handler::NautilusWsMessage},
};
use nautilus_common::{
    actor::{DataActor, DataActorConfig, DataActorCore},
    clients::DataClient,
    config::ConfigError,
    enums::Environment,
    live::runner::{replace_data_event_sender, replace_system_event_sender},
    messages::{
        DataEvent, DataResponse, SystemEvent,
        data::{
            DataResponseEnvelope, IntoInstrumentIds, RequestBars, RequestBookSnapshot,
            RequestInstrument, RequestInstruments, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeQuotes, SubscribeTrades, SubscriptionError,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeFundingRates,
            UnsubscribeIndexPrices, UnsubscribeInstrument, UnsubscribeQuotes, UnsubscribeTrades,
        },
        system::SocketState,
    },
    nautilus_actor,
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{
    SocketReconnectRegistry, SocketReconnectRequestOutcome,
    node::{LiveNode, LiveNodeHandle},
};
use nautilus_model::{
    data::{
        Bar, BarType, Data, FundingRateUpdate, IndexPriceUpdate, OrderBookDelta, OrderBookDeltas,
        QuoteTick, TradeTick,
    },
    enums::{AggressorSide, BookAction, BookType, OrderSide},
    identifiers::{ClientId, InstrumentId, TraderId},
    instruments::Instrument,
    types::{Currency, Price, Quantity},
};
use nautilus_network::{TransportError, websocket::TransportBackend};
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
    products_response: Option<Value>,
    product_response: Option<(&'static str, Value)>,
    product_response_once: Option<(usize, Value)>,
    book_response: Option<Value>,
    ticker_response: Option<Value>,
    candles_response: Option<Value>,
    book_failures: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    book_requests: Option<tokio::sync::mpsc::UnboundedSender<ProductBookQuery>>,
    // Counts single-product GETs so derivatives-poll tests can assert that
    // the REST path is reached at least once per poll tick.
    product_hits: Arc<AtomicUsize>,
    product_requests: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    // When true, `handle_product` blocks on `product_release` before replying
    // so concurrency tests can deterministically hold a REST call "in flight"
    // while they fire unsubscribe commands. Each successful `add_permits(1)`
    // on the semaphore releases exactly one stalled handler.
    product_stall_enabled: Arc<AtomicBool>,
    product_release: Arc<tokio::sync::Semaphore>,
    candle_requests: Option<tokio::sync::mpsc::UnboundedSender<(String, CandlesQuery)>>,
    trade_requests: Option<tokio::sync::mpsc::UnboundedSender<(String, String)>>,
    send_candles_before_ticker: bool,
    ws_connections: Option<tokio::sync::mpsc::UnboundedSender<WebSocket>>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            products_response: None,
            product_response: None,
            product_response_once: None,
            book_response: None,
            ticker_response: None,
            candles_response: None,
            book_failures: None,
            book_requests: None,
            product_hits: Arc::default(),
            product_requests: None,
            product_stall_enabled: Arc::default(),
            product_release: Arc::new(tokio::sync::Semaphore::new(0)),
            candle_requests: None,
            trade_requests: None,
            send_candles_before_ticker: false,
            ws_connections: None,
        }
    }
}

#[derive(Deserialize)]
struct ProductBookQuery {
    product_id: Option<String>,
    limit: Option<u32>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct CandlesQuery {
    start: i64,
    end: i64,
    granularity: String,
}

async fn handle_products(State(state): State<TestServerState>) -> impl IntoResponse {
    let products = state
        .products_response
        .unwrap_or_else(|| load_json("http_products.json"));
    Json(products)
}

async fn handle_product(
    State(state): State<TestServerState>,
    axum::extract::Path(product_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let request_index = state.product_hits.fetch_add(1, Ordering::SeqCst);

    if let Some(requests) = &state.product_requests {
        let _ = requests.send(product_id.clone());
    }

    if state.product_stall_enabled.load(Ordering::SeqCst) {
        // Block until the test adds a permit. `forget` keeps the permit
        // count at its released value so each `add_permits(1)` releases
        // exactly one stalled handler.
        if let Ok(permit) = state.product_release.clone().acquire_owned().await {
            permit.forget();
        }
    }

    if let Some((index, product)) = state.product_response_once
        && index == request_index
    {
        return Json(product).into_response();
    }

    if let Some((symbol, product)) = state.product_response
        && symbol == product_id
    {
        return Json(product).into_response();
    }

    if product_id == "BTC-USD" {
        let product = load_json("http_product.json");
        Json(product).into_response()
    } else if product_id == "UNSUPPORTED" {
        let mut product = load_json("http_product.json");
        product["product_id"] = json!("UNSUPPORTED");
        product["product_type"] = json!("UNKNOWN_PRODUCT_TYPE");
        Json(product).into_response()
    } else if product_id == "BIP-20DEC30-CDE" {
        Json(perpetual_poll_product("2026-04-22T15:00:00Z")).into_response()
    } else {
        (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "not found"})),
        )
            .into_response()
    }
}

fn perpetual_poll_product(funding_time: &str) -> Value {
    let payload = load_json("http_products_future.json");
    let mut product = payload["products"][0].clone();
    let details = &mut product["future_product_details"];
    details["index_price"] = json!("79190.103206");
    details["funding_rate"] = json!("0.000004");
    details["funding_time"] = json!(funding_time);
    details["funding_interval"] = json!("3600s");
    product
}

async fn handle_candles(
    State(state): State<TestServerState>,
    Path(product_id): Path<String>,
    Query(query): Query<CandlesQuery>,
) -> impl IntoResponse {
    if let Some(tx) = state.candle_requests {
        tx.send((product_id, query)).unwrap();
    }

    let candles = state
        .candles_response
        .unwrap_or_else(|| load_json("http_candles.json"));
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

    let ticker = state
        .ticker_response
        .unwrap_or_else(|| load_json("http_ticker.json"));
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

    let mut book = state
        .book_response
        .unwrap_or_else(|| load_json("http_product_book.json"));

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

    if let Some(tx) = state.book_requests {
        tx.send(query).unwrap();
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
    ws.on_upgrade(move |socket| async move {
        if let Some(connections) = state.ws_connections {
            connections.send(socket).expect("test receives WebSocket");
        } else {
            handle_ws_socket(socket, state.send_candles_before_ticker).await;
        }
    })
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

async fn start_request_client(
    state: TestServerState,
) -> (
    CoinbaseDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let addr = start_mock_server(state).await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let config = create_data_client_config(addr);
    let client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    (client, rx)
}

async fn receive_completion(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> DataEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("data channel closed");
            if !matches!(event, DataEvent::Data(_)) {
                return event;
            }
        }
    })
    .await
    .expect("timeout waiting for request completion")
}

async fn finish_request(
    client: &mut CoinbaseDataClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    request_id: UUID4,
    expected_error: Option<&str>,
) -> Option<DataResponse> {
    let event = receive_completion(rx).await;
    client.disconnect().await.unwrap();

    let response = match (event, expected_error) {
        (DataEvent::Response(response), None) => Some(response),
        (DataEvent::RequestFailed(failure), Some(reason)) => {
            assert_eq!(failure.request_id, request_id);
            assert!(failure.reason.contains(reason), "{}", failure.reason);
            failure.response
        }
        (event, reason) => panic!("Unexpected request completion {event:?} for {reason:?}"),
    };

    if let Some(response) = &response {
        assert_eq!(*response.correlation_id(), request_id);
    }

    assert!(rx.try_recv().is_err(), "unexpected second completion");
    response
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
#[case::default(None, 30)]
#[case::configured(Some(7), 7)]
#[tokio::test]
async fn test_data_client_websocket_connect_timeout(
    #[case] timeout_secs: Option<u64>,
    #[case] expected_secs: u64,
) {
    let handshake_started = Arc::new(tokio::sync::Notify::new());

    let router = create_test_router(TestServerState::default()).route(
        "/stalled-ws",
        get({
            let handshake_started = Arc::clone(&handshake_started);
            move |_: WebSocketUpgrade| async move {
                handshake_started.notify_one();
                std::future::pending::<Response>().await
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut config = create_data_client_config(addr);
    config.base_url_ws = Some(format!("ws://{addr}/stalled-ws"));
    if let Some(timeout_secs) = timeout_secs {
        config.ws_timeout_secs = timeout_secs;
    }

    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();

    let error = {
        let connect = client.connect();
        tokio::pin!(connect);
        tokio::select! {
            result = &mut connect => panic!("connection finished before the handshake stalled: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), handshake_started.notified()) => {
                result.expect("WebSocket upgrade request did not reach the server");
            }
        }

        tokio::time::pause();
        tokio::time::timeout(Duration::from_secs(expected_secs + 1), connect)
            .await
            .expect("connection did not enforce its configured timeout")
            .unwrap_err()
    };

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let Some(TransportError::Io(error)) = error.downcast_ref::<TransportError>() else {
        panic!("expected a WebSocket transport I/O error, found {error:#}");
    };

    assert_eq!(error.kind(), ErrorKind::TimedOut);
    assert_eq!(
        error.to_string(),
        format!("connection timed out after {expected_secs}s")
    );
    assert!(client.is_disconnected());
}

#[rstest]
fn test_data_client_rejects_zero_websocket_connect_timeout() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = CoinbaseDataClientConfig {
        ws_timeout_secs: 0,
        ..CoinbaseDataClientConfig::default()
    };

    let error = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap_err();

    assert_eq!(
        error.downcast_ref::<ConfigError>(),
        Some(&ConfigError::range("ws_timeout_secs", "must be positive"))
    );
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

const CANONICAL_TICK_PRODUCT: &str = "BTC-USD";
const ALIAS_TICK_PRODUCT: &str = "BTC-USDC";
const TICK_BARRIER_PRODUCT: &str = "ETH-USD";
const QUOTE_CHANNEL: CoinbaseWsChannel = CoinbaseWsChannel::Ticker;
const TRADE_CHANNEL: CoinbaseWsChannel = CoinbaseWsChannel::MarketTrades;

async fn tick_client(
    bootstrap_alias: bool,
    configure: impl FnOnce(SocketAddr) -> CoinbaseDataClientConfig,
) -> (
    CoinbaseDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    tokio::sync::mpsc::UnboundedReceiver<WebSocket>,
    SocketReconnectRegistry,
) {
    let mut products = load_json("http_products.json");
    let rows = products["products"].as_array_mut().unwrap();
    let mut barrier = rows
        .iter()
        .find(|product| product["product_id"] == CANONICAL_TICK_PRODUCT)
        .unwrap()
        .clone();
    barrier["product_id"] = json!(TICK_BARRIER_PRODUCT);
    barrier["base_currency_id"] = json!("ETH");
    barrier["alias_to"] = json!([]);
    rows.push(barrier);

    let alias_index = rows
        .iter()
        .position(|product| product["product_id"] == ALIAS_TICK_PRODUCT)
        .unwrap();
    let alias = &mut rows[alias_index];
    alias["price_increment"] = json!("0.001");
    alias["base_increment"] = json!("0.000001");

    let product_response =
        (!bootstrap_alias).then(|| (ALIAS_TICK_PRODUCT, rows.remove(alias_index)));
    let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_mock_server(TestServerState {
        products_response: Some(products),
        product_response,
        ws_connections: Some(ws_tx),
        ..TestServerState::default()
    })
    .await;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let registry = SocketReconnectRegistry::default();
    let client = registry
        .scope(|| CoinbaseDataClient::new(*COINBASE_CLIENT_ID, configure(addr)))
        .unwrap();
    (client, rx, ws_rx, registry)
}

async fn connect_tick_client(
    client: &mut CoinbaseDataClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
}

fn subscribe_ticks(client: &mut CoinbaseDataClient, channel: CoinbaseWsChannel, product: &str) {
    let id = InstrumentId::from(format!("{product}.COINBASE").as_str());
    let client_id = Some(*COINBASE_CLIENT_ID);
    let command_id = UUID4::new();
    let ts = UnixNanos::default();

    match channel {
        QUOTE_CHANNEL => client.subscribe_quotes(SubscribeQuotes::new(
            id, client_id, None, command_id, ts, None, None,
        )),
        TRADE_CHANNEL => client.subscribe_trades(SubscribeTrades::new(
            id, client_id, None, command_id, ts, None, None,
        )),
        _ => unreachable!(),
    }
    .unwrap();
}

fn unsubscribe_ticks(client: &mut CoinbaseDataClient, channel: CoinbaseWsChannel, product: &str) {
    let id = InstrumentId::from(format!("{product}.COINBASE").as_str());
    let client_id = Some(*COINBASE_CLIENT_ID);
    let command_id = UUID4::new();
    let ts = UnixNanos::default();

    match channel {
        QUOTE_CHANNEL => client.unsubscribe_quotes(&UnsubscribeQuotes::new(
            id, client_id, None, command_id, ts, None, None,
        )),
        TRADE_CHANNEL => client.unsubscribe_trades(&UnsubscribeTrades::new(
            id, client_id, None, command_id, ts, None, None,
        )),
        _ => unreachable!(),
    }
    .unwrap();
}

async fn next_tick_socket(
    sockets: &mut tokio::sync::mpsc::UnboundedReceiver<WebSocket>,
) -> WebSocket {
    tokio::time::timeout(Duration::from_secs(5), sockets.recv())
        .await
        .expect("WebSocket connection deadline")
        .expect("WebSocket connection channel open")
}

async fn next_tick_command(socket: &mut WebSocket) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.recv().await.unwrap().unwrap() {
                Message::Text(text) => {
                    let command = serde_json::from_str::<Value>(&text).unwrap();
                    if command["channel"] != "heartbeats" {
                        return command;
                    }
                }
                Message::Ping(data) => socket.send(Message::Pong(data)).await.unwrap(),
                message => panic!("Unexpected WebSocket message {message:?}"),
            }
        }
    })
    .await
    .expect("tick command deadline")
}

fn tick_command(action: &str, channel: CoinbaseWsChannel, product: &str) -> Value {
    json!({"type": action, "channel": channel, "product_ids": [product]})
}

async fn assert_tick_replay(socket: &mut WebSocket) {
    let mut replayed = [
        next_tick_command(socket).await,
        next_tick_command(socket).await,
    ];

    replayed.sort_by_cached_key(|command| command["channel"].to_string());
    assert_eq!(
        replayed,
        [
            tick_command("subscribe", TRADE_CHANNEL, CANONICAL_TICK_PRODUCT),
            tick_command("subscribe", QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT),
        ]
    );
}

async fn reconnect_tick_socket(
    registry: &SocketReconnectRegistry,
    sockets: &mut tokio::sync::mpsc::UnboundedReceiver<WebSocket>,
) -> WebSocket {
    let mut socket = reconnect_data_socket(registry, sockets).await;
    assert_tick_replay(&mut socket).await;
    socket
}

async fn reconnect_data_socket(
    registry: &SocketReconnectRegistry,
    sockets: &mut tokio::sync::mpsc::UnboundedReceiver<WebSocket>,
) -> WebSocket {
    let handle = registry
        .handle(*COINBASE_CLIENT_ID, Ustr::from("coinbase-data-streams"))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    next_tick_socket(sockets).await
}

async fn assert_tick_routes(
    socket: &mut WebSocket,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    round: u64,
    quote_products: &[&str],
    trade_products: &[&str],
) {
    let mut quotes = load_json("ws_ticker.json");
    quotes["sequence_num"] = json!(round * 3);
    quotes["timestamp"] = json!(format!("2026-04-07T14:30:03.{round:06}Z"));
    quotes["events"][0]["type"] = json!("update");
    let ticker = &mut quotes["events"][0]["tickers"][0];
    ticker["best_bid"] = json!("68900.004");
    ticker["best_ask"] = json!("68901.009");
    ticker["best_bid_quantity"] = json!("1.50000021");
    ticker["best_ask_quantity"] = json!("0.50000082");

    let mut trades = load_json("ws_market_trades.json");
    trades["sequence_num"] = json!(round * 3 + 1);
    let trade_id = 995_098_700 + round * 10;
    let rows = trades["events"][0]["trades"].as_array_mut().unwrap();
    for (index, (price, size)) in [("68900.504", "0.00150028"), ("68900.009", "0.05000089")]
        .into_iter()
        .enumerate()
    {
        rows[index]["trade_id"] = json!((trade_id + index as u64).to_string());
        rows[index]["price"] = json!(price);
        rows[index]["size"] = json!(size);
    }

    // The last quote signals that the handler drained both preceding frames
    let mut barrier = quotes.clone();
    barrier["sequence_num"] = json!(round * 3 + 2);
    barrier["events"][0]["tickers"][0]["product_id"] = json!(TICK_BARRIER_PRODUCT);

    for frame in [quotes, trades, barrier] {
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    let mut quotes = Vec::new();
    let mut trades = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.unwrap() {
                DataEvent::Data(Data::Quote(quote)) => {
                    if quote.instrument_id.symbol.as_str() == TICK_BARRIER_PRODUCT {
                        break;
                    }

                    quotes.push(quote);
                }
                DataEvent::Data(Data::Trade(trade)) => trades.push(trade),
                event => panic!("Unexpected data-client event {event:?}"),
            }
        }
    })
    .await
    .expect("tick dispatch deadline");

    assert_quote_destinations(&quotes, quote_products, round);
    assert_trade_destinations(&trades, trade_products, trade_id);
}

fn assert_quote_destinations(quotes: &[QuoteTick], products: &[&str], round: u64) {
    assert_eq!(quotes.len(), products.len());

    for product in products {
        let quote = quotes
            .iter()
            .find(|quote| quote.instrument_id.symbol.as_str() == *product)
            .expect("quote for subscribed product");

        let expected = if *product == ALIAS_TICK_PRODUCT {
            ["68900.004", "68901.009", "1.500000", "0.500001"]
        } else {
            ["68900.00", "68901.01", "1.50000021", "0.50000082"]
        };

        assert_eq!(
            quote.instrument_id.to_string(),
            format!("{product}.COINBASE")
        );
        assert_eq!(
            [
                quote.bid_price.to_string(),
                quote.ask_price.to_string(),
                quote.bid_size.to_string(),
                quote.ask_size.to_string()
            ],
            expected,
        );
        assert_eq!(
            quote.ts_event,
            UnixNanos::from(1_775_572_203_000_000_000 + round * 1_000)
        );
    }
}

fn assert_trade_destinations(trades: &[TradeTick], products: &[&str], trade_id: u64) {
    assert_eq!(trades.len(), products.len() * 2);

    for product in products {
        let ticks: Vec<_> = trades
            .iter()
            .filter(|trade| trade.instrument_id.symbol.as_str() == *product)
            .collect();
        assert_eq!(ticks.len(), 2);

        for (index, trade) in ticks.into_iter().enumerate() {
            let expected = if *product == ALIAS_TICK_PRODUCT {
                [("68900.504", "0.001500"), ("68900.009", "0.050001")]
            } else {
                [("68900.50", "0.00150028"), ("68900.01", "0.05000089")]
            };

            assert_eq!(
                trade.instrument_id.to_string(),
                format!("{product}.COINBASE")
            );
            assert_eq!(
                (trade.price.to_string(), trade.size.to_string()),
                (expected[index].0.to_string(), expected[index].1.to_string())
            );
            assert_eq!(
                trade.trade_id.as_str(),
                (trade_id + index as u64).to_string()
            );
            assert_eq!(
                trade.aggressor_side,
                [AggressorSide::Sell, AggressorSide::Buy][index]
            );
            assert_eq!(
                trade.ts_event,
                UnixNanos::from([1_775_572_202_789_012_000_u64, 1_775_572_202_800_000_000][index])
            );
        }
    }
}

#[rstest]
#[case::alias_quotes(QUOTE_CHANNEL, TRADE_CHANNEL)]
#[case::alias_trades(TRADE_CHANNEL, QUOTE_CHANNEL)]
#[tokio::test]
async fn test_data_client_routes_mixed_tick_aliases(
    #[case] alias_channel: CoinbaseWsChannel,
    #[case] canonical_channel: CoinbaseWsChannel,
) {
    let (mut client, mut rx, mut sockets, _) = tick_client(true, create_data_client_config).await;
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;

    for (channel, local_product, wire_product) in [
        (
            canonical_channel,
            CANONICAL_TICK_PRODUCT,
            CANONICAL_TICK_PRODUCT,
        ),
        (alias_channel, ALIAS_TICK_PRODUCT, CANONICAL_TICK_PRODUCT),
        (QUOTE_CHANNEL, TICK_BARRIER_PRODUCT, TICK_BARRIER_PRODUCT),
    ] {
        subscribe_ticks(&mut client, channel, local_product);
        assert_eq!(
            next_tick_command(&mut socket).await,
            tick_command("subscribe", channel, wire_product)
        );
    }

    let (quotes, trades) = if alias_channel == QUOTE_CHANNEL {
        ([ALIAS_TICK_PRODUCT], [CANONICAL_TICK_PRODUCT])
    } else {
        ([CANONICAL_TICK_PRODUCT], [ALIAS_TICK_PRODUCT])
    };

    assert_tick_routes(&mut socket, &mut rx, 1, &quotes, &trades).await;

    unsubscribe_ticks(&mut client, alias_channel, ALIAS_TICK_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", alias_channel, CANONICAL_TICK_PRODUCT)
    );

    let (quotes, trades) = if alias_channel == QUOTE_CHANNEL {
        (&[][..], &trades[..])
    } else {
        (&quotes[..], &[][..])
    };

    assert_tick_routes(&mut socket, &mut rx, 2, quotes, trades).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::alias_only(&[ALIAS_TICK_PRODUCT])]
#[case::both_owners(&[ALIAS_TICK_PRODUCT, CANONICAL_TICK_PRODUCT])]
#[tokio::test]
async fn test_data_client_resolves_tick_aliases_after_bootstrap(#[case] owners: &[&str]) {
    let (mut client, mut rx, mut sockets, _) = tick_client(true, create_data_client_config).await;

    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        for product in owners {
            subscribe_ticks(&mut client, channel, product);
        }
    }

    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;
    assert_tick_replay(&mut socket).await;

    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        subscribe_ticks(&mut client, channel, ALIAS_TICK_PRODUCT);
    }

    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT)
    );
    assert_tick_routes(&mut socket, &mut rx, 1, owners, owners).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::new_topic(false)]
#[case::shared_topic(true)]
#[tokio::test]
async fn test_data_client_resolves_tick_aliases_on_retry(#[case] canonical_active: bool) {
    let (mut client, mut rx, mut sockets, registry) =
        tick_client(false, create_data_client_config).await;
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;

    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        if canonical_active {
            subscribe_ticks(&mut client, channel, CANONICAL_TICK_PRODUCT);
            assert_eq!(
                next_tick_command(&mut socket).await,
                tick_command("subscribe", channel, CANONICAL_TICK_PRODUCT)
            );
        }

        subscribe_ticks(&mut client, channel, ALIAS_TICK_PRODUCT);
        assert_eq!(
            next_tick_command(&mut socket).await,
            tick_command("subscribe", channel, ALIAS_TICK_PRODUCT)
        );
    }

    let alias = InstrumentId::from("BTC-USDC.COINBASE");
    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            alias,
            None,
            None,
            Some(*COINBASE_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Data(Data::Instrument(instrument)) = event else {
        panic!("Expected aliased instrument, was {event:?}");
    };

    assert_eq!(instrument.id(), alias);

    let DataEvent::Response(DataResponse::Instrument(response)) = receive_completion(&mut rx).await
    else {
        panic!("Expected completion for aliased instrument");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.instrument_id, alias);

    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        subscribe_ticks(&mut client, channel, ALIAS_TICK_PRODUCT);

        if !canonical_active {
            assert_eq!(
                next_tick_command(&mut socket).await,
                tick_command("subscribe", channel, CANONICAL_TICK_PRODUCT)
            );
        }
    }

    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT)
    );

    let owners = if canonical_active {
        &[CANONICAL_TICK_PRODUCT, ALIAS_TICK_PRODUCT][..]
    } else {
        &[ALIAS_TICK_PRODUCT][..]
    };

    assert_tick_routes(&mut socket, &mut rx, 1, owners, owners).await;

    unsubscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT)
    );
    let mut socket = reconnect_tick_socket(&registry, &mut sockets).await;
    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT)
    );
    assert_tick_routes(&mut socket, &mut rx, 2, owners, owners).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::retire_alias(ALIAS_TICK_PRODUCT, CANONICAL_TICK_PRODUCT)]
#[case::retire_canonical(CANONICAL_TICK_PRODUCT, ALIAS_TICK_PRODUCT)]
#[tokio::test]
async fn test_data_client_shares_tick_topics_until_last_owner_leaves(
    #[case] retiring: &str,
    #[case] surviving: &str,
) {
    let (mut client, mut rx, mut sockets, registry) =
        tick_client(true, create_data_client_config).await;
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;
    let owners = [CANONICAL_TICK_PRODUCT, ALIAS_TICK_PRODUCT];
    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        for product in owners {
            subscribe_ticks(&mut client, channel, product);
        }

        subscribe_ticks(&mut client, channel, retiring);
    }

    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);

    for (channel, product) in [
        (QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT),
        (TRADE_CHANNEL, CANONICAL_TICK_PRODUCT),
        (QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    ] {
        assert_eq!(
            next_tick_command(&mut socket).await,
            tick_command("subscribe", channel, product)
        );
    }

    assert_tick_routes(&mut socket, &mut rx, 1, &owners, &owners).await;

    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        unsubscribe_ticks(&mut client, channel, retiring);
    }

    assert_tick_routes(&mut socket, &mut rx, 2, &[surviving], &[surviving]).await;
    unsubscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT)
    );

    let mut socket = reconnect_tick_socket(&registry, &mut sockets).await;
    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT)
    );
    assert_tick_routes(&mut socket, &mut rx, 3, &[surviving], &[surviving]).await;

    for channel in [QUOTE_CHANNEL, TRADE_CHANNEL] {
        unsubscribe_ticks(&mut client, channel, surviving);
        unsubscribe_ticks(&mut client, channel, surviving);
    }

    assert_tick_routes(&mut socket, &mut rx, 4, &[], &[]).await;
    unsubscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);

    for (channel, product) in [
        (QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT),
        (TRADE_CHANNEL, CANONICAL_TICK_PRODUCT),
        (QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    ] {
        assert_eq!(
            next_tick_command(&mut socket).await,
            tick_command("unsubscribe", channel, product)
        );
    }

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
#[case::partial_conversion(Some(json!("0")), true, Some("INVALID-USD"))]
#[case::partial_decode(Some(Value::Null), true, Some("decode products[1]"))]
#[case::all_failed(Some(Value::Null), false, Some("decode products[0]"))]
#[case::empty(None, false, None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instruments_completion(
    #[case] invalid_increment: Option<Value>,
    #[case] keep_valid: bool,
    #[case] expected_error: Option<&str>,
) {
    let mut products = Vec::new();

    if let Some(increment) = invalid_increment {
        let mut invalid_product = load_json("http_product.json");
        invalid_product["product_id"] = json!("INVALID-USD");
        invalid_product["price_increment"] = increment;

        if keep_valid {
            let response = load_json("http_products.json");
            products = response["products"].as_array().unwrap().clone();
            products.insert(1, invalid_product);
        } else {
            products.push(invalid_product);
        }
    }

    let state = TestServerState {
        products_response: Some(json!({"products": products})),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    let request_id = UUID4::new();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        Some(*COINBASE_VENUE),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instruments(request).unwrap();
    let response = finish_request(&mut client, &mut rx, request_id, expected_error).await;
    if keep_valid || expected_error.is_none() {
        let Some(DataResponse::Instruments(response)) = response else {
            panic!("Expected instruments payload, was: {response:?}");
        };

        let instruments = response
            .data
            .iter()
            .map(|instrument| instrument.id())
            .collect::<Vec<_>>();

        let expected = if keep_valid {
            vec![
                InstrumentId::from("BTC-USD.COINBASE"),
                InstrumentId::from("BTC-USDC.COINBASE"),
            ]
        } else {
            Vec::new()
        };

        assert_eq!(instruments, expected);
    } else {
        assert!(response.is_none());
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instrument() {
    let products = load_json("http_products.json");

    let state = TestServerState {
        products_response: Some(json!({"products": []})),
        product_response: Some(("BTC-USDC", products["products"][1].clone())),
        ..TestServerState::default()
    };

    let product_hits = state.product_hits.clone();
    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-USDC.COINBASE");
    let client_id = ClientId::from("INSTRUMENT-REQUEST");
    let request_id = UUID4::new();
    let params = Params::new([("source".to_owned(), json!("request_instrument"))].into());
    let ts_init = get_atomic_clock_realtime().get_time_ns();

    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(client_id),
        request_id,
        ts_init,
        Some(params.clone()),
    );

    client.request_instrument(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for instrument publication")
        .expect("channel closed");

    let DataEvent::Data(Data::Instrument(published)) = event else {
        panic!("Expected instrument publication, was: {event:?}");
    };

    let response = finish_request(&mut client, &mut rx, request_id, None)
        .await
        .unwrap();

    let DataResponse::Instrument(response) = response else {
        panic!("Expected instrument response, was: {response:?}");
    };

    assert_eq!(product_hits.load(Ordering::SeqCst), 1);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.id(), instrument_id);
    assert_eq!(response.data.raw_symbol(), instrument_id.symbol);
    assert_eq!(response.data.base_currency().unwrap().code, "BTC");
    assert_eq!(response.data.quote_currency().code, "USDC");
    assert_eq!(response.data.price_increment(), Price::from("0.01"));
    assert_eq!(response.data.size_increment(), Quantity::from("0.00000001"));
    assert_eq!(response.start, None);
    assert_eq!(response.end, None);
    assert_eq!(response.params, Some(params));
    assert!(ts_init <= response.data.ts_init());
    assert!(response.data.ts_init() <= response.ts_init);
    assert!(published.same_definition(&response.data));
    assert_eq!(published.ts_init(), response.data.ts_init());
}

#[rstest]
#[case::alias("USDC")]
#[case::unregistered_currency("XCOINBASEIDENTITY")]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instrument_rejects_foreign_product(#[case] quote: &str) {
    let products = load_json("http_products.json");
    let mut product = products["products"][1].clone();
    product["quote_currency_id"] = json!(quote);
    let currency = Currency::try_from_str(quote);

    let state = TestServerState {
        product_response: Some(("BTC-USD", product)),
        ..TestServerState::default()
    };

    let product_hits = state.product_hits.clone();
    let (mut client, mut rx) = start_request_client(state).await;

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let foreign_id = InstrumentId::from("BTC-USDC.COINBASE");
    let request_id = UUID4::new();
    let ts_init = UnixNanos::default();

    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        ts_init,
        None,
    );

    client.request_instrument(request).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for instrument failure")
        .expect("channel closed");

    client
        .subscribe_instrument(SubscribeInstrument::new(
            vec![instrument_id, foreign_id],
            Some(*COINBASE_CLIENT_ID),
            None,
            UUID4::new(),
            ts_init,
            None,
            None,
        ))
        .unwrap();
    client.disconnect().await.unwrap();

    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected instrument failure, was: {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(failure.response.is_none());
    assert!(
        failure
            .reason
            .contains("expected product 'BTC-USD', received 'BTC-USDC'"),
        "{}",
        failure.reason,
    );
    assert_eq!(product_hits.load(Ordering::SeqCst), 1);
    assert_eq!(Currency::try_from_str(quote), currency);
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "unexpected publication or second completion",
    );
}

#[rstest]
#[case::missing("MISSING.COINBASE", "404")]
#[case::filtered("UNSUPPORTED.COINBASE", "Unsupported product 'UNSUPPORTED'")]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instrument_failure(
    #[case] instrument: &str,
    #[case] reason: &str,
) {
    let (mut client, mut rx) = start_request_client(TestServerState::default()).await;
    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        InstrumentId::from(instrument),
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instrument(request).unwrap();
    let response = finish_request(&mut client, &mut rx, request_id, Some(reason)).await;
    assert!(response.is_none());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instrument_uses_newer_cached_definition() {
    let mut products = load_json("http_products.json");
    products["products"][0]["price_increment"] = json!("0.1");
    let (product_requests, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        products_response: Some(products),
        product_requests: Some(product_requests),
        ..TestServerState::default()
    };

    state.product_stall_enabled.store(true, Ordering::SeqCst);
    let release = state.product_release.clone();
    let (mut client, mut rx) = start_request_client(state).await;

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let client_id = Some(*COINBASE_CLIENT_ID);
    let ts_init = UnixNanos::default();
    let single_id = UUID4::new();

    let single = RequestInstrument::new(
        instrument_id,
        None,
        None,
        client_id,
        single_id,
        ts_init,
        None,
    );

    client.request_instrument(single).unwrap();
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();

    let list_id = UUID4::new();

    let list = RequestInstruments::new(
        None,
        None,
        client_id,
        Some(*COINBASE_VENUE),
        list_id,
        ts_init,
        None,
    );

    client.request_instruments(list).unwrap();
    let list_event = receive_completion(&mut rx).await;
    release.add_permits(1);
    let single_event = receive_completion(&mut rx).await;
    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::Instruments(list)) = list_event else {
        panic!("Expected instruments payload, was: {list_event:?}");
    };

    let DataEvent::Response(DataResponse::Instrument(single)) = single_event else {
        panic!("Expected instrument payload, was: {single_event:?}");
    };

    let newer = list
        .data
        .iter()
        .find(|instrument| instrument.id() == instrument_id)
        .unwrap();
    assert_eq!(list.correlation_id, list_id);
    assert_eq!(single.correlation_id, single_id);
    assert_eq!(single.instrument_id, instrument_id);
    assert_eq!(newer.price_precision(), 1);
    assert_eq!(single.data.price_precision(), newer.price_precision());
    assert_eq!(single.data.ts_init(), newer.ts_init());
    assert!(rx.try_recv().is_err(), "unexpected third completion");
}

#[rstest]
#[case::wrapped("BTC-USD", false)]
#[case::bare_alias("BTC-USDC", true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot(#[case] product: &str, #[case] bare: bool) {
    let mut book = load_json("http_product_book.json");
    book["pricebook"]["product_id"] = json!(product);
    let response = if bare { book["pricebook"].take() } else { book };
    let (book_requests, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        book_response: Some(response),
        book_requests: Some(book_requests),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(format!("{product}.COINBASE").as_str());
    let request_id = UUID4::new();

    let request = RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );
    client.request_book_snapshot(request).unwrap();
    let response = finish_request(&mut client, &mut rx, request_id, None).await;

    let Some(DataResponse::Book(response)) = response else {
        panic!("Expected Book response, was: {response:?}");
    };

    let query = requests.try_recv().unwrap();
    assert_eq!(query.product_id.as_deref(), Some(product));
    assert_eq!(query.limit, None);
    assert_eq!(response.client_id, *COINBASE_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, None);
    assert_eq!(response.end, None);
    assert_eq!(response.params, None);
    let book = &response.data;
    assert_eq!(book.instrument_id, instrument_id);
    assert_eq!(book.book_type, BookType::L2_MBP);
    assert_eq!(book.ts_last, UnixNanos::from(1_775_521_739_662_782_000));
    assert_eq!(book.bids(None).count(), 5);
    assert_eq!(book.asks(None).count(), 5);
    assert_eq!(book.best_bid_price(), Some(Price::from("68923.66")));
    assert_eq!(book.best_ask_price(), Some(Price::from("68923.67")));
    assert_eq!(book.best_bid_size(), Some(Quantity::from("0.17189468")));
    assert_eq!(book.best_ask_size(), Some(Quantity::from("0.16987193")));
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
#[case::foreign_wrapped("BTC-USD", "BTC-USDC", false)]
#[case::foreign_bare_before_parsing("BTC-USDC", "BTC-USD", true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot_rejects_mismatched_product(
    #[case] requested: &str,
    #[case] returned: &str,
    #[case] bare: bool,
) {
    let mut book = load_json("http_product_book.json");
    book["pricebook"]["product_id"] = json!(returned);
    let response = if bare {
        book["pricebook"]["time"] = json!("invalid");
        book["pricebook"].take()
    } else {
        book
    };

    let state = TestServerState {
        book_response: Some(response),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(format!("{requested}.COINBASE").as_str());
    let request_id = UUID4::new();

    let request = RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_book_snapshot(request).unwrap();

    let reason = format!("expected product '{requested}', received '{returned}'");
    let response = finish_request(&mut client, &mut rx, request_id, Some(&reason)).await;
    assert!(response.is_none());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot_decode_failure() {
    let state = TestServerState {
        book_response: Some(json!({"pricebook": []})),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();
    let request_id = UUID4::new();

    let request = RequestBookSnapshot::new(
        InstrumentId::from("BTC-USD.COINBASE"),
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_book_snapshot(request).unwrap();
    let response = finish_request(
        &mut client,
        &mut rx,
        request_id,
        Some("failed to decode price book"),
    )
    .await;
    assert!(response.is_none());
}

#[rstest]
#[case("1-HOUR", "ONE_HOUR", None, 1_712_204_401)]
#[case("4-HOUR", "FOUR_HOUR", None, 1_712_193_601)]
#[case::future_end("5-MINUTE", "FIVE_MINUTE", Some(1_712_211_600), 1_712_207_701)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_bars(
    #[case] interval: &str,
    #[case] granularity: &str,
    #[case] end: Option<i64>,
    #[case] query_end: i64,
) {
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
        end.map(|secs| Timestamp::from_second(secs).unwrap()),
        None,
        Some(*COINBASE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let clock = get_atomic_clock_realtime();
    clock.make_static();
    clock.set_time(UnixNanos::from(1_712_208_001_000_000_000));
    let submitted = client.request_bars(request);
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    clock.make_realtime();

    submitted.unwrap();
    let event = event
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

    let (product_id, query) = candle_rx.try_recv().unwrap();
    assert_eq!(product_id, "BTC-USD");
    assert_eq!(query.granularity, granularity);
    assert_eq!(query.end, query_end);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::bid("BID")]
#[case::ask("ASK")]
#[case::mid("MID")]
#[case::mark("MARK")]
#[case::index("INDEX")]
#[tokio::test]
async fn test_data_client_request_bars_rejects_unsupported_price_type(#[case] price_type: &str) {
    let (candle_tx, mut candle_rx) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        candle_requests: Some(candle_tx),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let bar_type =
        BarType::from(format!("BTC-USD.COINBASE-5-MINUTE-{price_type}-EXTERNAL").as_str());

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

    let result = client.request_bars(request);
    client.disconnect().await.unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        format!("Coinbase candles do not support {price_type} bars"),
    );
    assert_eq!(
        candle_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty),
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[derive(Debug)]
struct BarRequestActor {
    core: DataActorCore,
    handle: LiveNodeHandle,
    bar_type: BarType,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    limit: NonZeroUsize,
    request_id: Rc<Cell<Option<UUID4>>>,
    responses: Rc<RefCell<Vec<DataResponseEnvelope>>>,
}

nautilus_actor!(BarRequestActor);

impl DataActor for BarRequestActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let request_id = self.request_bars(
            self.bar_type,
            self.start,
            self.end,
            Some(self.limit),
            Some(*COINBASE_CLIENT_ID),
            None,
        )?;
        self.request_id.set(Some(request_id));
        Ok(())
    }

    fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
        self.responses.borrow_mut().push(response.clone());
        self.handle.stop();
        Ok(())
    }
}

#[rstest]
#[case::bounded(
    Some(0), Some(1_798_019_700), 2, None, None, &[1, 2], (1_798_018_800, 1_798_019_400)
)]
#[case::partial(
    Some(0),
    Some(1_798_019_700),
    2,
    Some(2),
    Some("failed to decode candles[2]: invalid type: null, expected a string"),
    &[0, 2],
    (1_798_018_800, 1_798_019_400)
)]
#[case::outside_end(
    Some(0), Some(1_798_019_700), 2, Some(0), None, &[1, 2], (1_798_018_800, 1_798_019_400)
)]
#[case::fractional_start(
    Some(1), Some(1_798_019_700), 3, Some(3), None, &[1, 2], (1_798_018_800, 1_798_019_400)
)]
#[case::start_only(
    Some(0), None, 3, None, None, &[0, 1, 2], (1_798_018_800, 1_798_019_600)
)]
#[case::end_only(
    None, Some(1_798_019_820), 1, None, None, &[2], (1_798_019_220, 1_798_019_520)
)]
#[tokio::test]
async fn test_data_engine_request_bounded_bars(
    #[case] start_offset_ns: Option<i32>,
    #[case] end_secs: Option<i64>,
    #[case] limit: usize,
    #[case] invalid_row: Option<usize>,
    #[case] failure_reason: Option<&str>,
    #[case] retained: &[usize],
    #[case] query_bounds: (i64, i64),
) {
    let mut candles = load_json("http_candles_five_minute.json");
    if let Some(index) = invalid_row {
        candles["candles"][index]["open"] = Value::Null;
    }

    let (candle_tx, mut candle_rx) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_mock_server(TestServerState {
        candles_response: Some(candles),
        candle_requests: Some(candle_tx),
        ..TestServerState::default()
    })
    .await;

    let start = start_offset_ns.map(|nanos| Timestamp::new(1_798_019_100, nanos).unwrap());
    let end = end_secs.map(|secs| Timestamp::from_second(secs).unwrap());
    let fetch_time = UnixNanos::from(1_798_019_900_000_000_042);
    let bar_type = BarType::from("BTC-USD.COINBASE-5-MINUTE-LAST-EXTERNAL");
    let request_id = Rc::new(Cell::new(None));
    let responses = Rc::new(RefCell::new(Vec::new()));
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_name("CoinbaseBarRequests")
        .with_reconciliation(false)
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(CoinbaseDataClientFactory::new()),
            Box::new(create_data_client_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();
    node.add_actor(BarRequestActor {
        core: DataActorCore::new(DataActorConfig::default()),
        handle: node.handle(),
        bar_type,
        start,
        end,
        limit: NonZeroUsize::new(limit).unwrap(),
        request_id: request_id.clone(),
        responses: responses.clone(),
    })
    .unwrap();

    let clock = get_atomic_clock_realtime();
    clock.make_static();
    clock.set_time(fetch_time);
    let result = tokio::time::timeout(Duration::from_secs(15), node.run()).await;
    clock.make_realtime();
    result.expect("bounded bars request must complete").unwrap();

    let responses = responses.borrow();

    let [envelope] = responses.as_slice() else {
        panic!("Expected one completed response, was {responses:?}");
    };

    let request_id = request_id.get().unwrap();

    let Some(DataResponse::Bars(response)) = envelope.response() else {
        panic!("Expected bars response, was {envelope:?}");
    };

    let eligible_bars = [
        Bar::new(
            bar_type,
            Price::from("47159.47"),
            Price::from("47166.50"),
            Price::from("47125.47"),
            Price::from("47132.47"),
            Quantity::from("5.85301358"),
            UnixNanos::from(1_798_018_800_000_000_000),
            UnixNanos::from(1_798_019_100_000_000_000),
        ),
        Bar::new(
            bar_type,
            Price::from("47132.47"),
            Price::from("47147.08"),
            Price::from("47099.65"),
            Price::from("47110.67"),
            Quantity::from("8.00673737"),
            UnixNanos::from(1_798_019_100_000_000_000),
            UnixNanos::from(1_798_019_400_000_000_000),
        ),
        Bar::new(
            bar_type,
            Price::from("47110.66"),
            Price::from("47147.31"),
            Price::from("47078.03"),
            Price::from("47098.71"),
            Quantity::from("11.25586641"),
            UnixNanos::from(1_798_019_400_000_000_000),
            UnixNanos::from(1_798_019_700_000_000_000),
        ),
    ];

    assert_eq!(
        response.data.as_ref(),
        retained
            .iter()
            .map(|&index| eligible_bars[index])
            .collect::<Vec<_>>()
    );
    assert_eq!(*envelope.correlation_id(), request_id);
    assert!(envelope.completed());
    assert_eq!(envelope.failure_reason(), failure_reason);
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *COINBASE_CLIENT_ID);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.start, start.map(Into::into));
    assert_eq!(response.end, end.map(Into::into));
    assert_eq!(response.ts_init, fetch_time);
    assert_eq!(response.params, None);
    assert_eq!(
        candle_rx.try_recv().unwrap(),
        (
            "BTC-USD".to_owned(),
            CandlesQuery {
                start: query_bounds.0,
                end: query_bounds.1,
                granularity: "FIVE_MINUTE".to_owned(),
            },
        ),
    );
}

#[rstest]
#[case::partial(Some("18446744074"))]
#[case::empty(None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_bars_completion(#[case] invalid_start: Option<&str>) {
    let mut candles = load_json("http_candles.json");
    let rows = candles["candles"].as_array_mut().unwrap();
    if let Some(start) = invalid_start {
        let mut invalid = rows[0].clone();
        invalid["start"] = json!(start);
        rows.insert(1, invalid);
    } else {
        rows.clear();
    }

    let state = TestServerState {
        candles_response: Some(candles),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();
    let bar_type = BarType::from("BTC-USD.COINBASE-1-HOUR-LAST-EXTERNAL");
    let request_id = UUID4::new();

    let request = RequestBars::new(
        bar_type,
        None,
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_bars(request).unwrap();
    let expected_error = invalid_start.map(|_| "epoch seconds out of range");
    let response = finish_request(&mut client, &mut rx, request_id, expected_error)
        .await
        .expect("missing bars payload");

    let expected = if invalid_start.is_some() {
        vec![1_712_188_800_000_000_000, 1_712_192_400_000_000_000]
    } else {
        Vec::new()
    };

    let DataResponse::Bars(response) = response else {
        panic!("Expected bars payload, was: {response:?}");
    };

    let timestamps = response
        .data
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect::<Vec<_>>();
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(timestamps, expected);
}

#[rstest]
#[case::older("1712185200", Some(Value::Null), 1, None)]
#[case::between_retained("1712190600", Some(json!("invalid")), 2, Some("failed to convert candle"))]
#[case::newer("1712196000", Some(json!("invalid")), 1, Some("failed to convert candle"))]
#[case::unknown("invalid", None, 1, Some("Failed to parse epoch seconds"))]
#[case::overflowing_future("18446744073", None, 1, None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_bars_limits_failure_to_selected_rows(
    #[case] invalid_start: &str,
    #[case] invalid_open: Option<Value>,
    #[case] limit: usize,
    #[case] expected_error: Option<&str>,
) {
    let mut candles = load_json("http_candles.json");
    let rows = candles["candles"].as_array_mut().unwrap();
    let mut invalid = rows[0].clone();
    invalid["start"] = json!(invalid_start);
    if let Some(open) = invalid_open {
        invalid["open"] = open;
    }

    rows.insert(0, invalid);

    let state = TestServerState {
        candles_response: Some(candles),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();
    let bar_type = BarType::from("BTC-USD.COINBASE-30-MINUTE-LAST-EXTERNAL");
    let start = Timestamp::from_second(1_712_181_600).unwrap();
    let end = Timestamp::from_second(1_712_199_600).unwrap();
    let request_id = UUID4::new();

    let request = RequestBars::new(
        bar_type,
        Some(start),
        Some(end),
        NonZeroUsize::new(limit),
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_bars(request).unwrap();
    let response = finish_request(&mut client, &mut rx, request_id, expected_error).await;

    let Some(DataResponse::Bars(response)) = response else {
        panic!("Expected bars payload, was: {response:?}");
    };

    let timestamps = response
        .data
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect::<Vec<_>>();
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.start, Some(UnixNanos::from(start)));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    let expected = [1_712_188_800_000_000_000, 1_712_192_400_000_000_000];
    assert_eq!(timestamps, expected[expected.len() - limit..]);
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
#[case::partial_conversion("trade_id", json!(""), Some("failed to convert trade"))]
#[case::partial_decode("trade_id", Value::Null, Some("decode trades[1]"))]
#[case::partial_metadata(
    "best_bid",
    Value::Null,
    Some("failed to decode trades response metadata")
)]
#[case::empty("trades", json!([]), None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_trades_completion(
    #[case] field: &str,
    #[case] value: Value,
    #[case] expected_error: Option<&str>,
) {
    let mut ticker = load_json("http_ticker.json");
    if field == "trade_id" {
        let rows = ticker["trades"].as_array_mut().unwrap();
        let mut invalid = rows[0].clone();
        invalid["trade_id"] = value;
        rows.insert(1, invalid);
    } else {
        ticker[field] = value;
    }

    let state = TestServerState {
        ticker_response: Some(ticker),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let request_id = UUID4::new();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_trades(request).unwrap();
    let response = finish_request(&mut client, &mut rx, request_id, expected_error)
        .await
        .expect("missing trades payload");

    let expected = if expected_error.is_some() {
        vec!["995098661", "995098662", "995098663"]
    } else {
        Vec::new()
    };

    let DataResponse::Trades(response) = response else {
        panic!("Expected trades payload, was: {response:?}");
    };

    let ids = response
        .data
        .iter()
        .map(|trade| trade.trade_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(response.instrument_ids, [instrument_id]);
    assert_eq!(ids, expected);
}

#[rstest]
#[case::mixed(1..2, "BTC-USDC", true)]
#[case::all_foreign(0..3, "ETH-USD", false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_trades_rejects_unexpected_products(
    #[case] foreign_rows: Range<usize>,
    #[case] foreign_product: &str,
    #[case] expect_partial: bool,
) {
    let mut ticker = load_json("http_ticker.json");
    let trades = ticker["trades"].as_array_mut().unwrap();
    let foreign_index = foreign_rows.start;

    for trade in &mut trades[foreign_rows] {
        trade["product_id"] = json!(foreign_product);
    }

    if expect_partial {
        trades[foreign_index]["price"] = json!("invalid");
        trades[foreign_index]["size"] = json!("invalid");
    }

    let state = TestServerState {
        ticker_response: Some(ticker),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let client_id = ClientId::from("TRADE-REQUEST");
    let request_id = UUID4::new();
    let start = "2026-04-07T00:28:57.2Z".parse::<Timestamp>().unwrap();
    let end = "2026-04-07T00:28:58.6Z".parse::<Timestamp>().unwrap();
    let params = Params::new([("source".to_owned(), json!("request_trades"))].into());
    let request_ts = get_atomic_clock_realtime().get_time_ns();

    let request = RequestTrades::new(
        instrument_id,
        Some(start),
        Some(end),
        None,
        Some(client_id),
        request_id,
        request_ts,
        Some(params.clone()),
    );

    client.request_trades(request).unwrap();
    let reason = format!(
        "trades[{foreign_index}]: expected product 'BTC-USD', received '{foreign_product}'",
    );
    let response = finish_request(&mut client, &mut rx, request_id, Some(&reason)).await;

    if !expect_partial {
        assert!(
            response.is_none(),
            "Unexpected partial response: {response:?}"
        );
        return;
    }

    let Some(DataResponse::Trades(response)) = response else {
        panic!("Expected trades payload, was: {response:?}");
    };

    assert_eq!(response.instrument_ids, [instrument_id]);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.start, Some(UnixNanos::from(start)));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert_eq!(response.params, Some(params));
    assert!(response.ts_init >= request_ts);

    let trades: Vec<_> = response
        .data
        .iter()
        .map(|trade| {
            assert_eq!(trade.instrument_id, instrument_id);
            assert_eq!(trade.price.precision, 2);
            assert_eq!(trade.size.precision, 8);
            assert_eq!(trade.ts_init, trade.ts_event);

            (
                trade.trade_id.as_str(),
                trade.price,
                trade.size,
                trade.aggressor_side,
                trade.ts_event.as_u64(),
            )
        })
        .collect();

    assert_eq!(
        trades,
        [
            (
                "995098661",
                Price::from("68924.94"),
                Quantity::from("0.01450854"),
                AggressorSide::Sell,
                1_775_521_737_296_283_000,
            ),
            (
                "995098663",
                Price::from("68923.67"),
                Quantity::from("0.00064000"),
                AggressorSide::Buy,
                1_775_521_738_544_778_000,
            ),
        ]
    );
}

#[rstest]
#[case::conversion("BTC-USD", json!("invalid"))]
#[case::decode("BTC-USD", Value::Null)]
#[case::foreign_product("ETH-USD", json!("invalid"))]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_trades_ignores_malformed_out_of_range_rows(
    #[case] product: &str,
    #[case] price: Value,
) {
    let mut ticker = load_json("http_ticker.json");
    ticker["trades"][0]["product_id"] = json!(product);
    ticker["trades"][0]["price"] = price;

    let state = TestServerState {
        ticker_response: Some(ticker),
        ..TestServerState::default()
    };

    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let end = "2026-04-07T00:28:58.4Z".parse().unwrap();
    let request_id = UUID4::new();

    let request = RequestTrades::new(
        instrument_id,
        None,
        Some(end),
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_trades(request).unwrap();
    let response = finish_request(&mut client, &mut rx, request_id, None).await;

    let Some(DataResponse::Trades(response)) = response else {
        panic!("Expected trades payload, was: {response:?}");
    };

    let ids = response
        .data
        .iter()
        .map(|trade| trade.trade_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(response.instrument_ids, [instrument_id]);
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert_eq!(ids, ["995098661", "995098662"]);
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

#[tokio::test]
async fn test_ws_routes_candles_using_direct_bar_type_registrations() {
    let addr = start_mock_server(TestServerState::default()).await;
    let url = format!("ws://{addr}/ws");
    let mut client = CoinbaseWebSocketClient::new(&url, TransportBackend::default(), None);
    let products: ProductsResponse =
        serde_json::from_value(load_json("http_products.json")).unwrap();
    let canonical = Ustr::from("BTC-USD");
    let alias = Ustr::from("BTC-USDC");
    let product = products
        .products
        .iter()
        .find(|p| p.product_id == alias)
        .unwrap();
    let instrument = parse_instrument(product, UnixNanos::default()).unwrap();
    client.initialize_instruments(vec![instrument]).await;
    client.register_subscription_alias(canonical, alias);

    let persisted = BarType::from("BTC-USDC.COINBASE-1-MINUTE-LAST-EXTERNAL");
    let added = BarType::from("BTC-USDC.COINBASE-15-MINUTE-LAST-EXTERNAL");
    client.register_bar_type(canonical.to_string(), persisted);
    client.connect().await.unwrap();

    for bar_type in [persisted, added] {
        if bar_type == added {
            client.add_bar_type(canonical.to_string(), added).await;
        }

        client
            .subscribe(CoinbaseWsChannel::Candles, &[canonical])
            .await
            .unwrap();

        let bar = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next_message().await.unwrap() {
                    NautilusWsMessage::Bar(bar) => break bar,
                    NautilusWsMessage::SequenceGap { .. } => (),
                    message => panic!("Unexpected WebSocket message {message:?}"),
                }
            }
        })
        .await
        .expect("direct candle deadline");

        assert_eq!(bar.bar_type, bar_type);
        assert_eq!(
            [
                bar.open.to_string(),
                bar.high.to_string(),
                bar.low.to_string(),
                bar.close.to_string(),
                bar.volume.to_string(),
            ],
            [
                "68900.00",
                "68950.00",
                "68850.00",
                "68920.50",
                "42.15000000"
            ],
        );
        assert_eq!(bar.ts_event, UnixNanos::from(1_775_521_800_000_000_000));
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::retire_alias(ALIAS_TICK_PRODUCT, CANONICAL_TICK_PRODUCT)]
#[case::retire_canonical(CANONICAL_TICK_PRODUCT, ALIAS_TICK_PRODUCT)]
#[tokio::test]
async fn test_data_client_shares_candle_topic_until_last_owner_leaves(
    #[case] retiring: &str,
    #[case] surviving: &str,
) {
    let (mut client, mut rx, mut sockets, registry) =
        tick_client(true, create_data_client_config).await;
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;
    let candle_channel = CoinbaseWsChannel::Candles;
    let owners = [CANONICAL_TICK_PRODUCT, ALIAS_TICK_PRODUCT];
    let bar_types = owners.map(live_bar_type);

    let subscription = SubscribeBars::new(
        bar_types,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let duplicate = subscription.with_bar_types(live_bar_type(retiring));
    client.subscribe_bars(subscription).unwrap();
    client.subscribe_bars(duplicate).unwrap();
    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);

    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", candle_channel, CANONICAL_TICK_PRODUCT),
    );
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    );

    let retire = UnsubscribeBars::new(
        live_bar_type(retiring),
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let unsupported = BarType::from(format!("{retiring}.COINBASE-1-MINUTE-LAST-EXTERNAL").as_str());
    client
        .unsubscribe_bars(&retire.with_bar_types(unsupported))
        .unwrap();
    assert_bar_routes(&mut socket, &mut rx, 1, &owners).await;

    client.unsubscribe_bars(&retire).unwrap();
    client.unsubscribe_bars(&retire).unwrap();
    assert_bar_routes(&mut socket, &mut rx, 2, &[surviving]).await;
    unsubscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    );

    let handle = registry
        .handle(*COINBASE_CLIENT_ID, Ustr::from("coinbase-data-streams"))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let mut socket = next_tick_socket(&mut sockets).await;
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", candle_channel, CANONICAL_TICK_PRODUCT),
    );
    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    );
    assert_bar_routes(&mut socket, &mut rx, 3, &[surviving]).await;

    let retire = retire.with_bar_types(live_bar_type(surviving));
    client.unsubscribe_bars(&retire).unwrap();
    client.unsubscribe_bars(&retire).unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", candle_channel, CANONICAL_TICK_PRODUCT),
    );
    assert_bar_routes(&mut socket, &mut rx, 4, &[]).await;
    unsubscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_preconnect_book_alias_survives_reconnect_and_reset_retires_demand() {
    let (mut client, mut rx, mut sockets, registry) =
        tick_client(true, |addr| CoinbaseDataClientConfig {
            book_snapshot_timeout_secs: 0,
            ..create_data_client_config(addr)
        })
        .await;

    let alias = InstrumentId::from("BTC-USDC.COINBASE");
    let canonical = InstrumentId::from("BTC-USD.COINBASE");

    let wire_subscribe = tick_command(
        "subscribe",
        CoinbaseWsChannel::Level2,
        CANONICAL_TICK_PRODUCT,
    );
    let fixture = "ws_l2_data_snapshot.json";

    client.subscribe_book_deltas(subscribe_book(alias)).unwrap();
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;
    assert_eq!(next_tick_command(&mut socket).await, wire_subscribe);
    let initial = book_deltas_from_frame(&mut socket, &mut rx, alias, fixture, 0).await;

    let mut socket = reconnect_data_socket(&registry, &mut sockets).await;
    assert_eq!(next_tick_command(&mut socket).await, wire_subscribe);
    let replayed = book_deltas_from_frame(&mut socket, &mut rx, alias, fixture, 0).await;

    client.reset().unwrap();
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;

    subscribe_ticks(&mut client, QUOTE_CHANNEL, TICK_BARRIER_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, TICK_BARRIER_PRODUCT),
    );

    client
        .subscribe_book_deltas(subscribe_book(canonical))
        .unwrap();
    assert_eq!(next_tick_command(&mut socket).await, wire_subscribe);
    let fresh = book_deltas_from_frame(&mut socket, &mut rx, canonical, fixture, 0).await;

    assert_eq!(initial.deltas[1].order.price.to_string(), "68900.000");
    assert_eq!(replayed.deltas[1].order.price.to_string(), "68900.000");
    assert_eq!(fresh.deltas[1].order.price.to_string(), "68900.00");
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_data_client_retires_book_alias_before_canonical_subscription() {
    let (mut client, mut rx, mut sockets, _) = tick_client(true, create_data_client_config).await;
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;
    let alias = InstrumentId::from("BTC-USDC.COINBASE");
    let canonical = InstrumentId::from("BTC-USD.COINBASE");
    let book_command =
        |action| tick_command(action, CoinbaseWsChannel::Level2, CANONICAL_TICK_PRODUCT);

    let unsubscribe = |id| {
        UnsubscribeBookDeltas::new(
            id,
            Some(*COINBASE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe_book(alias)).unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        book_command("subscribe")
    );
    let fixture = "ws_l2_data_snapshot.json";
    let initial = book_deltas_from_frame(&mut socket, &mut rx, alias, fixture, 0).await;
    assert_eq!(initial.deltas[1].order.price.to_string(), "68900.000");
    assert_eq!(initial.deltas[1].order.size.to_string(), "1.500000");

    client.unsubscribe_book_deltas(&unsubscribe(alias)).unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        book_command("unsubscribe")
    );
    client
        .subscribe_book_deltas(subscribe_book(canonical))
        .unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        book_command("subscribe")
    );

    // The ticker write follows confirmation of the second book write on this socket
    subscribe_ticks(&mut client, QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("subscribe", QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT),
    );
    let mut fresh = load_json(fixture);
    fresh["events"][0]["updates"][0]["new_quantity"] = json!("3.12345678");
    let snapshot = send_book_frame(&mut socket, &mut rx, canonical, fresh, 1).await;
    let update_fixture = "ws_l2_data_update.json";
    let updates = load_json(update_fixture);
    let update = send_book_frame(&mut socket, &mut rx, canonical, updates, 2).await;

    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_book_levels(
        &snapshot.deltas[1..],
        &[
            (BookAction::Add, OrderSide::Buy, "68900.00", "3.12345678"),
            (BookAction::Add, OrderSide::Buy, "68899.50", "0.75000000"),
            (BookAction::Add, OrderSide::Buy, "68899.00", "2.30000000"),
            (BookAction::Add, OrderSide::Sell, "68901.00", "0.50000000"),
            (BookAction::Add, OrderSide::Sell, "68901.50", "1.20000000"),
            (BookAction::Add, OrderSide::Sell, "68902.00", "0.80000000"),
        ],
    );
    assert_book_levels(
        &update.deltas,
        &[
            (BookAction::Update, OrderSide::Buy, "68900.00", "2.00000000"),
            (
                BookAction::Delete,
                OrderSide::Sell,
                "68901.00",
                "0.00000000",
            ),
        ],
    );

    client
        .unsubscribe_book_deltas(&unsubscribe(canonical))
        .unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        book_command("unsubscribe")
    );

    for (sequence, filename) in [(3, update_fixture), (4, "ws_ticker.json")] {
        let frame = load_json(filename);
        send_frame(&mut socket, frame, sequence).await;
    }

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("ticker deadline after book unsubscribe")
        .expect("data event channel open");

    let DataEvent::Data(Data::Quote(quote)) = event else {
        panic!("Expected only the ticker after book unsubscribe, received {event:?}");
    };

    assert_eq!(quote.instrument_id, canonical);
    unsubscribe_ticks(&mut client, QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT);
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command("unsubscribe", QUOTE_CHANNEL, CANONICAL_TICK_PRODUCT),
    );
    client.disconnect().await.unwrap();
}

fn subscribe_book(id: InstrumentId) -> SubscribeBookDeltas {
    SubscribeBookDeltas::new(
        id,
        BookType::L2_MBP,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    )
}

async fn book_deltas_from_frame(
    socket: &mut WebSocket,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    id: InstrumentId,
    filename: &str,
    sequence: u64,
) -> OrderBookDeltas {
    let frame = load_json(filename);
    let deltas = send_book_frame(socket, rx, id, frame, sequence).await;
    assert_eq!(deltas.deltas.len(), 7);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    deltas
}

async fn send_book_frame(
    socket: &mut WebSocket,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    id: InstrumentId,
    frame: Value,
    sequence: u64,
) -> OrderBookDeltas {
    send_frame(socket, frame, sequence).await;

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("book deltas deadline")
        .expect("data event channel open");

    let DataEvent::Data(Data::BookDeltas(deltas)) = event else {
        panic!("Expected book deltas, received {event:?}");
    };

    assert_eq!(deltas.instrument_id, id);

    for delta in &deltas.deltas {
        assert_eq!(delta.instrument_id, id);
    }

    *deltas
}

async fn send_frame(socket: &mut WebSocket, mut frame: Value, sequence: u64) {
    frame["sequence_num"] = json!(sequence);
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

fn assert_book_levels(levels: &[OrderBookDelta], expected: &[(BookAction, OrderSide, &str, &str)]) {
    assert_eq!(levels.len(), expected.len());

    for (level, &(action, side, price, size)) in levels.iter().zip(expected) {
        assert_eq!(level.action, action);
        assert_eq!(level.order.side, Some(side));
        assert_eq!(level.order.price.to_string(), price);
        assert_eq!(level.order.size.to_string(), size);
    }
}

#[rstest]
#[case::canonical_book(CANONICAL_TICK_PRODUCT, ALIAS_TICK_PRODUCT, "68900.00", "1.50000000")]
#[case::aliased_book(ALIAS_TICK_PRODUCT, CANONICAL_TICK_PRODUCT, "68900.000", "1.500000")]
#[tokio::test]
async fn test_data_client_routes_candle_and_book_aliases_independently(
    #[case] book_product: &str,
    #[case] candle_product: &str,
    #[case] price: &str,
    #[case] size: &str,
) {
    let (mut client, mut rx, mut sockets, _) = tick_client(true, create_data_client_config).await;
    connect_tick_client(&mut client, &mut rx).await;
    let mut socket = next_tick_socket(&mut sockets).await;
    let book_id = InstrumentId::from(format!("{book_product}.COINBASE").as_str());

    let book = SubscribeBookDeltas::new(
        book_id,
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

    client.subscribe_book_deltas(book).unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command(
            "subscribe",
            CoinbaseWsChannel::Level2,
            CANONICAL_TICK_PRODUCT
        ),
    );

    let candle = SubscribeBars::new(
        live_bar_type(candle_product),
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_bars(candle).unwrap();
    assert_eq!(
        next_tick_command(&mut socket).await,
        tick_command(
            "subscribe",
            CoinbaseWsChannel::Candles,
            CANONICAL_TICK_PRODUCT
        ),
    );

    let snapshot = load_json_str("ws_l2_data_snapshot.json");
    socket.send(Message::Text(snapshot.into())).await.unwrap();
    let mut candle = candle_frame(1);
    candle["sequence_num"] = json!(1);
    socket
        .send(Message::Text(candle.to_string().into()))
        .await
        .unwrap();

    let (deltas, bar) = tokio::time::timeout(Duration::from_secs(5), async {
        let deltas = rx.recv().await.unwrap();

        let DataEvent::Data(Data::BookDeltas(deltas)) = deltas else {
            panic!("Expected book deltas, received {deltas:?}");
        };

        let bar = rx.recv().await.unwrap();

        let DataEvent::Data(Data::Bar(bar)) = bar else {
            panic!("Expected bar, received {bar:?}");
        };

        (deltas, bar)
    })
    .await
    .expect("book and candle dispatch deadline");

    assert_eq!(deltas.instrument_id, book_id);
    assert_eq!(deltas.deltas.len(), 7);
    assert_eq!(deltas.deltas[1].order.price.to_string(), price);
    assert_eq!(deltas.deltas[1].order.size.to_string(), size);
    assert_candle_bar(&bar, candle_product, 1);

    client.disconnect().await.unwrap();
}

fn live_bar_type(product: &str) -> BarType {
    BarType::from(format!("{product}.COINBASE-5-MINUTE-LAST-EXTERNAL").as_str())
}

fn candle_frame(round: u64) -> Value {
    let mut frame = load_json("ws_candles.json");
    frame["sequence_num"] = json!(round * 2);
    let candle = &mut frame["events"][0]["candles"][0];
    candle["start"] = json!((1_775_521_800 + round * 300).to_string());
    candle["open"] = json!("68900.004");
    candle["high"] = json!("68950.006");
    candle["low"] = json!("68849.994");
    candle["close"] = json!("68920.509");
    candle["volume"] = json!("42.15000082");
    frame
}

async fn assert_bar_routes(
    socket: &mut WebSocket,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    round: u64,
    products: &[&str],
) {
    let mut barrier = load_json("ws_ticker.json");
    barrier["sequence_num"] = json!(round * 2 + 1);
    barrier["events"][0]["tickers"][0]["product_id"] = json!(TICK_BARRIER_PRODUCT);

    for frame in [candle_frame(round), barrier] {
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    let mut bars = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.unwrap() {
                DataEvent::Data(Data::Bar(bar)) => bars.push(bar),
                DataEvent::Data(Data::Quote(quote)) => {
                    assert_eq!(quote.instrument_id.symbol.as_str(), TICK_BARRIER_PRODUCT);
                    break;
                }
                event => panic!("Unexpected data-client event {event:?}"),
            }
        }
    })
    .await
    .expect("candle dispatch deadline");

    assert_eq!(bars.len(), products.len());

    for &product in products {
        let bar = bars
            .iter()
            .find(|bar| bar.bar_type.instrument_id().symbol.as_str() == product)
            .expect("bar for subscribed product");
        assert_candle_bar(bar, product, round);
        assert_eq!(bar.ts_init, bars[0].ts_init);
    }
}

fn assert_candle_bar(bar: &Bar, product: &str, round: u64) {
    let expected = if product == ALIAS_TICK_PRODUCT {
        [
            "68900.004",
            "68950.006",
            "68849.994",
            "68920.509",
            "42.150001",
        ]
    } else {
        [
            "68900.00",
            "68950.01",
            "68849.99",
            "68920.51",
            "42.15000082",
        ]
    };

    assert_eq!(bar.bar_type, live_bar_type(product));
    assert_eq!(
        [
            bar.open.to_string(),
            bar.high.to_string(),
            bar.low.to_string(),
            bar.close.to_string(),
            bar.volume.to_string(),
        ],
        expected,
    );
    assert_eq!(
        bar.ts_event,
        UnixNanos::from((1_775_521_800 + round * 300) * 1_000_000_000),
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_book_snapshot_does_not_retry_on_failure() {
    let (book_failures, mut failures) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        book_failures: Some(book_failures),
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
    let request_id = UUID4::new();

    let request = RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );
    client.request_book_snapshot(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for book snapshot failure")
        .expect("channel closed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected book snapshot failure, was: {event:?}");
    };

    client.disconnect().await.unwrap();

    assert_eq!(failure.request_id, request_id);
    assert!(failure.reason.contains("503"), "{}", failure.reason);
    assert!(failure.response.is_none());
    assert_eq!(failures.try_recv(), Ok(()));
    assert_eq!(
        failures.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    );
    assert!(rx.try_recv().is_err(), "unexpected second completion");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_shutdown_cancels_pending_and_refuses_new_requests() {
    let (product_requests, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        product_requests: Some(product_requests),
        ..TestServerState::default()
    };

    state.product_stall_enabled.store(true, Ordering::SeqCst);
    let (mut client, mut rx) = start_request_client(state).await;
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let bar_type = BarType::from("BTC-USD.COINBASE-1-HOUR-LAST-EXTERNAL");
    let client_id = Some(*COINBASE_CLIENT_ID);
    let ts_init = UnixNanos::default();
    let request_id = UUID4::new();

    let pending = RequestInstrument::new(
        instrument_id,
        None,
        None,
        client_id,
        request_id,
        ts_init,
        None,
    );

    client.request_instrument(pending).unwrap();
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("timeout waiting for pending request to reach the server")
        .expect("product request channel closed");

    client.stop().unwrap();

    let instruments = RequestInstruments::new(
        None,
        None,
        client_id,
        Some(*COINBASE_VENUE),
        UUID4::new(),
        ts_init,
        None,
    );

    let instrument = RequestInstrument::new(
        instrument_id,
        None,
        None,
        client_id,
        UUID4::new(),
        ts_init,
        None,
    );

    let book =
        RequestBookSnapshot::new(instrument_id, None, client_id, UUID4::new(), ts_init, None);

    let trades = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        client_id,
        UUID4::new(),
        ts_init,
        None,
    );

    let bars = RequestBars::new(
        bar_type,
        None,
        None,
        None,
        client_id,
        UUID4::new(),
        ts_init,
        None,
    );

    let refusals = [
        client.request_instruments(instruments),
        client.request_instrument(instrument),
        client.request_book_snapshot(book),
        client.request_trades(trades),
        client.request_bars(bars),
    ];

    client.disconnect().await.unwrap();
    let event = receive_completion(&mut rx).await;

    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected cancellation failure, was: {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(failure.reason, "instrument request cancelled");
    assert!(failure.response.is_none());

    for refusal in refusals {
        assert_eq!(
            refusal.unwrap_err().to_string(),
            "task group admission is closed"
        );
    }

    assert!(rx.try_recv().is_err(), "unexpected second completion");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_drop_completes_pending_request() {
    let (product_requests, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        product_requests: Some(product_requests),
        ..TestServerState::default()
    };

    state.product_stall_enabled.store(true, Ordering::SeqCst);
    let (client, mut rx) = start_request_client(state).await;
    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        InstrumentId::from("BTC-USD.COINBASE"),
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instrument(request).unwrap();
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("timeout waiting for the pending request to reach the server")
        .expect("product request channel closed");

    drop(client);
    let event = receive_completion(&mut rx).await;

    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected cancellation failure, was: {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(failure.reason, "instrument request cancelled");
    assert!(failure.response.is_none());
    assert!(rx.try_recv().is_err(), "unexpected second completion");
}

// Build the deriv-poll subscribe/unsubscribe commands for the
// lifecycle tests below. Keeps the individual tests readable.
fn subscribe_index_cmd(instrument_ids: impl IntoInstrumentIds) -> SubscribeIndexPrices {
    SubscribeIndexPrices::new(
        instrument_ids,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn subscribe_funding_cmd(instrument_ids: impl IntoInstrumentIds) -> SubscribeFundingRates {
    SubscribeFundingRates::new(
        instrument_ids,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_index_cmd(instrument_ids: impl IntoInstrumentIds) -> UnsubscribeIndexPrices {
    UnsubscribeIndexPrices::new(
        instrument_ids,
        Some(*COINBASE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_funding_cmd(instrument_ids: impl IntoInstrumentIds) -> UnsubscribeFundingRates {
    UnsubscribeFundingRates::new(
        instrument_ids,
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

async fn start_stalled_poll_server(
    state: TestServerState,
) -> (
    SocketAddr,
    Arc<tokio::sync::Semaphore>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (product_requests, requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        product_requests: Some(product_requests),
        ..state
    };

    state.product_stall_enabled.store(true, Ordering::SeqCst);
    let release = state.product_release.clone();
    let addr = start_mock_server(state).await;
    (addr, release, requests)
}

async fn expect_poll_request(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
) -> String {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("timeout waiting for derivatives poll request")
        .expect("product request channel closed")
}

async fn receive_index_and_funding(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> (IndexPriceUpdate, FundingRateUpdate) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut index = None;
        let mut funding = None;

        loop {
            match rx.recv().await.expect("data channel closed") {
                DataEvent::Data(Data::IndexPrice(update)) => index = Some(update),
                DataEvent::Data(Data::FundingRate(update)) => funding = Some(update),
                _ => {}
            }

            if let (Some(index), Some(funding)) = (index, funding) {
                break (index, funding);
            }
        }
    })
    .await
    .expect("timeout waiting for index price and funding rate")
}

async fn assert_poll_stops(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    message: &str,
) {
    let window = Duration::from_secs(DERIV_POLL_INTERVAL_SECS) + Duration::from_millis(500);
    tokio::time::timeout(window, requests.recv())
        .await
        .expect_err(message);
}

#[rstest]
#[case::index(false)]
#[case::funding(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_derivatives_subscription_eligibility(#[case] funding: bool) {
    let spot = InstrumentId::from("BTC-USD.COINBASE");
    let dated = InstrumentId::from("BIT-24APR26-CDE.COINBASE");
    let perpetual = InstrumentId::from("BIP-20DEC30-CDE.COINBASE");
    let instruments = [dated, spot, perpetual];

    let accepted = if funding {
        vec![perpetual]
    } else {
        vec![dated, perpetual]
    };

    let mut products = load_json("http_products_future.json");
    let spot_product = load_json("http_product.json");
    products["products"]
        .as_array_mut()
        .unwrap()
        .push(spot_product);

    let state = TestServerState {
        products_response: Some(products),
        ..TestServerState::default()
    };

    let (addr, _release, mut requests) = start_stalled_poll_server(state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let config = create_deriv_data_client_config(addr);
    let mut client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let result = if funding {
        client.subscribe_funding_rates(subscribe_funding_cmd(instruments))
    } else {
        client.subscribe_index_prices(subscribe_index_cmd(instruments))
    };

    let rejection = result.unwrap_err().downcast::<SubscriptionError>().unwrap();
    assert_eq!(rejection.instrument_ids_accepted, accepted);
    assert!(rejection.bar_types_accepted.is_empty());

    let mut polled = Vec::new();

    for _ in &accepted {
        let product_id = expect_poll_request(&mut requests).await;
        polled.push(product_id);
    }

    polled.sort_unstable();
    let mut expected_products: Vec<_> = accepted.iter().map(|id| id.symbol.as_str()).collect();
    expected_products.sort_unstable();
    assert_eq!(polled, expected_products);

    if funding {
        client
            .unsubscribe_funding_rates(&unsubscribe_funding_cmd(accepted))
            .unwrap();
    } else {
        client
            .unsubscribe_index_prices(&unsubscribe_index_cmd(accepted))
            .unwrap();
    }

    assert_poll_stops(
        &mut requests,
        "unsupported subscriptions must not start polls",
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_subscribe_index_and_funding_emits_both_kinds() {
    let now = Timestamp::now();
    let next_funding = now.checked_add(Duration::from_secs(3600)).unwrap();
    let elapsed_funding_time = now.checked_sub(Duration::from_secs(3600)).unwrap();

    let state = TestServerState {
        product_response: Some((
            "BIP-20DEC30-CDE",
            perpetual_poll_product(&next_funding.to_string()),
        )),
        product_response_once: Some((1, perpetual_poll_product(&elapsed_funding_time.to_string()))),
        ..TestServerState::default()
    };

    let (addr, release, mut requests) = start_stalled_poll_server(state).await;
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

    // The first poll may snapshot its flags before the second subscription is registered
    expect_poll_request(&mut requests).await;
    release.add_permits(1);
    expect_poll_request(&mut requests).await;

    while rx.try_recv().is_ok() {}

    release.add_permits(1);
    let (elapsed_index, elapsed_funding) = receive_index_and_funding(&mut rx).await;

    expect_poll_request(&mut requests).await;
    release.add_permits(1);
    let (ip, fr) = receive_index_and_funding(&mut rx).await;

    assert_eq!(elapsed_index.instrument_id, instrument_id);
    assert_eq!(elapsed_index.value.as_decimal().to_string(), "79190.103206");
    assert_eq!(elapsed_funding.instrument_id, instrument_id);
    assert_eq!(elapsed_funding.rate.to_string(), "0.000004");
    assert_eq!(elapsed_funding.interval, Some(60));
    assert_eq!(elapsed_funding.next_funding_ns, None);
    assert_eq!(elapsed_funding.ts_event, elapsed_index.ts_event);
    assert_eq!(elapsed_funding.ts_init, elapsed_index.ts_init);

    assert_eq!(ip.instrument_id, instrument_id);
    assert_eq!(
        ip.value.as_decimal().to_string(),
        "79190.103206",
        "index price preserved at full precision"
    );

    assert_eq!(fr.instrument_id, instrument_id);
    assert_eq!(fr.rate.to_string(), "0.000004");
    assert_eq!(fr.interval, Some(60));
    assert_eq!(fr.next_funding_ns, Some(UnixNanos::from(next_funding)));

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

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_derivatives_poll_skips_foreign_product_and_resumes() {
    let next_funding = Timestamp::now()
        .checked_add(Duration::from_secs(3600))
        .unwrap();
    let products = load_json("http_products_future.json");
    let mut foreign_product = products["products"][1].clone();
    assert_eq!(foreign_product["product_id"], "BIT-24APR26-CDE");
    let details = &mut foreign_product["future_product_details"];
    details["index_price"] = json!("70123.456789");
    details["funding_rate"] = json!("-0.000032");
    details["funding_time"] = json!("2026-04-22T16:00:00Z");
    details["funding_interval"] = json!("7200s");

    let (product_requests, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let state = TestServerState {
        product_response: Some((
            "BIP-20DEC30-CDE",
            perpetual_poll_product(&next_funding.to_string()),
        )),
        product_response_once: Some((1, foreign_product)),
        product_requests: Some(product_requests),
        ..TestServerState::default()
    };

    state.product_stall_enabled.store(true, Ordering::SeqCst);
    let release = state.product_release.clone();
    let addr = start_mock_server(state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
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

    // The first poll may snapshot its flags before the second subscription is registered
    expect_poll_request(&mut requests).await;
    release.add_permits(1);
    expect_poll_request(&mut requests).await;

    while rx.try_recv().is_ok() {}

    release.add_permits(1);
    expect_poll_request(&mut requests).await;

    let foreign_updates: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| {
            matches!(
                event,
                DataEvent::Data(Data::IndexPrice(_) | Data::FundingRate(_))
            )
        })
        .collect();

    assert!(
        foreign_updates.is_empty(),
        "Foreign product leaked derivatives updates: {foreign_updates:?}"
    );

    release.add_permits(1);

    let (index, funding) = receive_index_and_funding(&mut rx).await;

    client.disconnect().await.unwrap();

    assert_eq!(index.instrument_id, instrument_id);
    assert_eq!(index.value.as_decimal().to_string(), "79190.103206");
    assert_eq!(index.ts_init, index.ts_event);
    assert_eq!(funding.instrument_id, instrument_id);
    assert_eq!(funding.rate.to_string(), "0.000004");
    assert_eq!(funding.interval, Some(60));
    assert_eq!(funding.next_funding_ns, Some(UnixNanos::from(next_funding)));
    assert_eq!(funding.ts_event, index.ts_event);
    assert_eq!(funding.ts_init, index.ts_init);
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
    let (addr, release, mut requests) = start_stalled_poll_server(TestServerState::default()).await;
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
    let (addr, release, mut requests) = start_stalled_poll_server(TestServerState::default()).await;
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
