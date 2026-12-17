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

//! Integration tests for the Polymarket data client.
//!
//! Exercises selected `DataClient` subscription and request surfaces against axum mocks for the
//! Gamma, CLOB public, and Data API endpoints.

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::get,
};
use futures_util::StreamExt;
use jiff::{SignedDuration, Timestamp, tz::Offset};
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_data_event_sender, replace_system_event_sender},
    messages::{
        DataEvent, DataResponse, SystemEvent,
        data::{
            DataRequestFailed, RequestBookSnapshot, RequestCustomData, RequestInstrument,
            RequestInstruments, RequestTrades, SubscribeBookDeltas, SubscribeBookDepth,
            SubscribeCustomData, SubscribeInstrument, SubscribeInstrumentClose,
            SubscribeInstrumentStatus, SubscribeQuotes, SubscribeTrades, UnsubscribeInstrument,
            UnsubscribeQuotes, UnsubscribeTrades,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{Data as NautilusData, DataType},
    enums::BookType,
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use nautilus_network::{retry::RetryConfig, websocket::TransportBackend};
use nautilus_polymarket::{
    common::consts::{POLYMARKET_CLIENT_ID, POLYMARKET_VENUE},
    config::PolymarketDataClientConfig,
    data::PolymarketDataClient,
    data_types::{PolymarketCryptoPrice, PolymarketCryptoTwap, PolymarketEquityPrice},
    http::{
        clob::PolymarketClobPublicClient, data_api::PolymarketDataApiHttpClient,
        gamma::PolymarketGammaHttpClient,
    },
    websocket::pool::PolymarketMarketConnectionPool,
};
use nautilus_testkit::events::collect_data_events_until_response;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, from_str, json, to_string};

const TEST_CONDITION_ID: &str =
    "0x78443f961b9a65869dcb39359de9960165c7e5cbad0904eac7f29cd77872a63b";
const TEST_TOKEN_ID_YES: &str =
    "104239898038807136052399800151408521467737075933964991162589336683346093173875";

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn future_end_date_string() -> String {
    let future_date = Offset::UTC
        .to_datetime(Timestamp::now() + SignedDuration::from_hours(24 * 365))
        .date();
    format!("{}T00:00:00Z", future_date.strftime("%Y-%m-%d"))
}

fn set_future_end_date(value: &mut Value) {
    let end_date = future_end_date_string();
    let end_date_iso = end_date[..10].to_string();
    if let Some(root) = value.as_object_mut() {
        root.insert("endDate".to_string(), Value::String(end_date.clone()));
        root.insert("endDateIso".to_string(), Value::String(end_date_iso));
        if let Some(events) = root.get_mut("events").and_then(Value::as_array_mut) {
            for event in events {
                if let Some(event_obj) = event.as_object_mut() {
                    event_obj.insert("endDate".to_string(), Value::String(end_date.clone()));
                }
            }
        }
    }
}

fn gamma_market_request_fixture() -> Value {
    let mut value = load_json("gamma_market.json");
    set_future_end_date(&mut value);
    value
}

fn gamma_market_for_protocol(version: &str) -> Value {
    let mut market = gamma_market_request_fixture();
    market["version"] = json!(version);
    if version == "v2" {
        market["positionIds"] = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["clobTokenIds"] = json!(to_string(&["101", "202"]).unwrap());
    }

    market
}

type GammaReply = (Value, Option<Arc<tokio::sync::Semaphore>>);

#[derive(Clone, Default)]
struct TestServerState {
    gamma_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    gamma_replies: Arc<tokio::sync::Mutex<VecDeque<GammaReply>>>,
    gamma_request_count: Arc<AtomicUsize>,
    book_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    book_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    trades_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    trades_request_count: Arc<AtomicUsize>,
    reject_data_requests: Arc<AtomicBool>,
    market_upgrade_status: Arc<AtomicU16>,
    market_upgrade_attempts: Arc<AtomicUsize>,
    market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    market_snapshot: Arc<tokio::sync::Mutex<Option<Value>>>,
    polybolt_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
}

async fn handle_gamma_markets(
    State(state): State<TestServerState>,
) -> Result<Json<Value>, StatusCode> {
    state.gamma_request_count.fetch_add(1, Ordering::Relaxed);

    if state.reject_data_requests.load(Ordering::Relaxed) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let reply = state.gamma_replies.lock().await.pop_front();
    if let Some((body, release)) = reply {
        if let Some(release) = release {
            release.acquire().await.unwrap().forget();
        }

        return Ok(Json(body));
    }

    let body = state
        .gamma_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| serde_json::json!([]));
    Ok(Json(body))
}

async fn handle_gamma_markets_keyset(
    State(state): State<TestServerState>,
) -> Result<Json<Value>, StatusCode> {
    let Json(markets) = handle_gamma_markets(State(state)).await?;
    Ok(Json(serde_json::json!({"markets": markets})))
}

async fn handle_book(
    State(state): State<TestServerState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    state.book_queries.lock().await.push(query);

    if state.reject_data_requests.load(Ordering::Relaxed) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let body = state
        .book_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| load_json("clob_book_response.json"));
    Ok(Json(body))
}

async fn handle_trades(State(state): State<TestServerState>) -> Response {
    state.trades_request_count.fetch_add(1, Ordering::Relaxed);

    if state.reject_data_requests.load(Ordering::Relaxed) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // Overrides carry the page's rows; the envelope is the v2 response shape.
    let rows = state
        .trades_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| json!([]));
    Json(json!({
        "data": rows,
        "pagination": {
            "limit": 500,
            "offset": 0,
            "has_more": false,
            "next_cursor": null,
        },
    }))
    .into_response()
}

async fn handle_market_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<TestServerState>,
) -> Response {
    state
        .market_upgrade_attempts
        .fetch_add(1, Ordering::Relaxed);
    let status = state.market_upgrade_status.swap(0, Ordering::Relaxed);
    if status != 0 {
        return StatusCode::from_u16(status).unwrap().into_response();
    }

    ws.on_upgrade(move |socket| handle_market_socket(socket, state))
}

async fn handle_market_socket(mut socket: WebSocket, state: TestServerState) {
    while let Some(result) = socket.next().await {
        let Ok(msg) = result else { break };
        match msg {
            Message::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if payload.get("type").and_then(Value::as_str) == Some("market")
                    || payload.get("operation").and_then(Value::as_str).is_some()
                {
                    let subscribes = payload["operation"] != "unsubscribe";
                    state.market_payloads.lock().await.push(payload);

                    if subscribes
                        && let Some(snapshot) = state.market_snapshot.lock().await.clone()
                        && socket
                            .send(Message::Text(snapshot.to_string().into()))
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

// Minimal PolyBolt venue: acknowledges auth and subscriptions (never recording the auth
// payload), then serves captured updates for each supported price channel.
async fn handle_polybolt_socket(mut socket: WebSocket, state: TestServerState) {
    while let Some(result) = socket.next().await {
        let Ok(message) = result else { break };
        match message {
            Message::Text(text) => {
                if handle_polybolt_request(&mut socket, &state, &text)
                    .await
                    .is_err()
                {
                    return;
                }
            }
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

async fn handle_polybolt_request(
    socket: &mut WebSocket,
    state: &TestServerState,
    text: &str,
) -> Result<(), axum::Error> {
    let Ok(payload) = serde_json::from_str::<Value>(text) else {
        return Ok(());
    };

    let op = payload["op"].as_str().unwrap_or_default();
    state.polybolt_payloads.lock().await.push(if op == "auth" {
        json!({"op": "auth"})
    } else {
        payload.clone()
    });

    for reply in polybolt_replies(&payload) {
        socket.send(Message::Text(reply.to_string().into())).await?;
    }

    Ok(())
}

fn polybolt_replies(payload: &Value) -> Vec<Value> {
    let op = payload["op"].as_str().unwrap_or_default();
    let mut replies = match op {
        "auth" => vec![json!({"op": "authed", "rid": payload["rid"]})],
        "subscribe" | "unsubscribe" => payload["subscriptions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|subscription| {
                json!({
                    "op": format!("{op}d"),
                    "channel": subscription["channel"],
                    "rid": payload["rid"],
                })
            })
            .collect(),
        _ => Vec::new(),
    };

    if op == "subscribe" {
        replies.extend(
            payload["subscriptions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|subscription| {
                    let fixture = match subscription["channel"].as_str()? {
                        "price.crypto" => "polybolt_crypto_price_update.json",
                        "price.crypto.twap" => "polybolt_crypto_twap_update.json",
                        "price.equity" => "polybolt_equity_price_update.json",
                        _ => return None,
                    };

                    let mut reply = load_json(fixture);
                    let timestamp = reply["payload"]["timestamp"].as_u64().unwrap();
                    reply["ts"] = json!(timestamp + 111);
                    if subscription["channel"] == "price.equity" {
                        reply["payload"]["received_at"] = json!(timestamp + 222);
                        reply["payload"]["is_carried_forward"] = json!(true);
                    }

                    Some(reply)
                }),
        );
    }

    replies
}

async fn handle_polybolt_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<TestServerState>,
) -> Response {
    ws.on_upgrade(move |socket| handle_polybolt_socket(socket, state))
}

fn create_router(state: TestServerState) -> Router {
    Router::new()
        .route("/markets", get(handle_gamma_markets))
        .route("/markets/keyset", get(handle_gamma_markets_keyset))
        .route("/book", get(handle_book))
        .route("/v2/trades", get(handle_trades))
        .route("/ws/market", get(handle_market_upgrade))
        .route("/polybolt", get(handle_polybolt_upgrade))
        .with_state(state)
}

fn crypto_twap_data_type(symbol: &str, window_seconds: u64) -> DataType {
    let metadata = Params::new(
        [
            ("symbol".to_string(), Value::String(symbol.to_string())),
            (
                "window_seconds".to_string(),
                Value::Number(window_seconds.into()),
            ),
        ]
        .into(),
    );

    DataType::new("PolymarketCryptoTwap", Some(metadata), None)
}

async fn start_mock_server(state: TestServerState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let addr = listener.local_addr().expect("local_addr");
    let router = create_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
    addr
}

fn create_test_data_client(
    addr: SocketAddr,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_data_client_with_new_markets(addr, false)
}

#[rstest]
#[tokio::test]
async fn test_connect_without_new_markets_does_not_open_market_socket() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _data_rx) = registry.scope(|| create_test_data_client(addr));
    let endpoint = ustr::Ustr::from("polymarket-market-streams");

    client.connect().await.expect("connect data client");

    let event = tokio::time::timeout(Duration::from_millis(300), system_rx.recv()).await;
    assert!(
        event.is_err(),
        "idle connect must not open a market socket, was {event:?}"
    );
    assert!(registry.handle(*POLYMARKET_CLIENT_ID, endpoint).is_none());

    client.disconnect().await.expect("disconnect data client");
}

#[rstest]
#[case::rate_limited(StatusCode::TOO_MANY_REQUESTS)]
#[case::unavailable(StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test]
async fn test_subscribe_retries_initial_market_connection(#[case] status: StatusCode) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(json!([gamma_market_request_fixture()]));
    state
        .market_upgrade_status
        .store(status.as_u16(), Ordering::Relaxed);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut data_rx) = create_test_data_client(addr);

    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            yes_instrument_id(),
            None,
            None,
            Some(*POLYMARKET_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("prime instrument cache");
    let _ =
        collect_data_events_until_response(&mut data_rx, request_id, Duration::from_secs(5)).await;

    client.connect().await.expect("connect data client");
    assert_eq!(state.market_upgrade_attempts.load(Ordering::Relaxed), 0);

    let subscription = SubscribeQuotes::new(
        yes_instrument_id(),
        Some(*POLYMARKET_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client
        .subscribe_quotes(subscription)
        .expect("subscribe quotes");

    wait_for_market_payload_count(&state, 1, false, Duration::from_secs(5)).await;

    assert_eq!(state.market_upgrade_attempts.load(Ordering::Relaxed), 2);
    assert_eq!(
        *state.market_payloads.lock().await,
        vec![json!({
            "assets_ids": [TEST_TOKEN_ID_YES],
            "type": "market",
            "initial_dump": true,
        })],
    );

    client.disconnect().await.expect("disconnect data client");
}

#[rstest]
#[tokio::test]
async fn test_connect_with_new_markets_emits_market_socket_state_change() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _data_rx) =
        registry.scope(|| create_test_data_client_with_new_markets(addr, true));

    client.connect().await.expect("connect data client");

    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("wait for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = ustr::Ustr::from("polymarket-market-streams");
    let handle = registry.handle(*POLYMARKET_CLIENT_ID, endpoint).unwrap();

    assert_eq!(change.client_id, *POLYMARKET_CLIENT_ID);
    assert_eq!(change.venue, Some(*POLYMARKET_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    client.disconnect().await.expect("disconnect data client");
    assert!(registry.handle(*POLYMARKET_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[case("PolymarketCryptoPrice", "price.crypto", "BTCUSD", None)]
#[case("PolymarketCryptoTwap", "price.crypto.twap", "BTCUSD", Some(60))]
#[case("PolymarketEquityPrice", "price.equity", "AAPL", None)]
#[tokio::test]
async fn test_subscribe_reference_price_authenticates_sends_exact_channel_and_emits_exact_update(
    #[case] type_name: &str,
    #[case] channel: &str,
    #[case] symbol: &str,
    #[case] window_seconds: Option<u64>,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut data_rx) = create_test_data_client(addr);

    let data_type = match window_seconds {
        Some(window) => crypto_twap_data_type(symbol, window),
        None => {
            let metadata = Params::new([("symbol".to_string(), json!(symbol))].into());
            DataType::new(type_name, Some(metadata), None)
        }
    };

    let started = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();

    client
        .subscribe(SubscribeCustomData::new(
            Some(*POLYMARKET_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe reference price");
    client.connect().await.expect("connect data client");

    let custom = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = data_rx.recv().await.expect("data event channel closed");
            if let DataEvent::Data(NautilusData::Custom(custom)) = event {
                break custom;
            }
        }
    })
    .await
    .expect("wait for reference-price custom data");

    let finished = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();
    let requests = state.polybolt_payloads.lock().await.clone();
    let mut filter = json!({"symbol": symbol.to_ascii_lowercase()});
    if let Some(window) = window_seconds {
        filter["window_seconds"] = json!(window);
    }

    assert_eq!(custom.data_type, data_type);
    assert!((started..=finished).contains(&custom.data.ts_init()));

    match type_name {
        "PolymarketCryptoPrice" => {
            let payload = custom
                .data
                .as_any()
                .downcast_ref::<PolymarketCryptoPrice>()
                .unwrap();
            assert_eq!(payload.symbol, "btcusd");
            assert_eq!(payload.source, "chainlink");
            assert_eq!(payload.value, dec!(84290.833784311415570432));
            assert_eq!(payload.price_timestamp_ms, 1_791_355_667_000);
            assert_eq!(payload.message_timestamp_ms, 1_791_355_667_111);
            assert_eq!(payload.ts_event, UnixNanos::from(1_791_355_667_000_000_000));
        }
        "PolymarketCryptoTwap" => {
            let payload = custom
                .data
                .as_any()
                .downcast_ref::<PolymarketCryptoTwap>()
                .unwrap();
            assert_eq!(payload.symbol, "btcusd");
            assert_eq!(payload.source, "chainlink");
            assert_eq!(payload.window_seconds, 60);
            assert_eq!(payload.value, dec!(84291.577380840025358336));
            assert_eq!(payload.observation_timestamp_ms, 1_791_355_667_000);
            assert_eq!(payload.message_timestamp_ms, 1_791_355_667_111);
            assert_eq!(payload.ts_event, UnixNanos::from(1_791_355_667_000_000_000));
        }
        "PolymarketEquityPrice" => {
            let payload = custom
                .data
                .as_any()
                .downcast_ref::<PolymarketEquityPrice>()
                .unwrap();
            assert_eq!(payload.symbol, "aapl");
            assert_eq!(payload.source, "pyth");
            assert_eq!(payload.value, dec!(333.81));
            assert_eq!(payload.price_timestamp_ms, 1_791_355_668_000);
            assert_eq!(payload.message_timestamp_ms, 1_791_355_668_111);
            assert_eq!(payload.received_at_ms, Some(1_791_355_668_222));
            assert!(payload.is_carried_forward);
            assert_eq!(payload.ts_event, UnixNanos::from(1_791_355_668_000_000_000));
        }
        _ => panic!("unexpected test type {type_name}"),
    }

    assert_eq!(
        requests,
        vec![
            json!({"op": "auth"}),
            json!({
                "op": "subscribe",
                "subscriptions": [{"channel": channel, "filter": filter}],
            }),
        ],
        "auth must precede the subscribe and the auth payload must never be recorded",
    );

    client.disconnect().await.expect("disconnect data client");
}

fn create_test_data_client_with_new_markets(
    addr: SocketAddr,
    subscribe_new_markets: bool,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_data_client_with_resolution_options(
        addr,
        subscribe_new_markets,
        PolymarketDataClientConfig::default().resolve_poll_enabled,
    )
}

fn create_test_data_client_with_resolution_options(
    addr: SocketAddr,
    subscribe_new_markets: bool,
    resolve_poll_enabled: bool,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_data_client_with_config(
        addr,
        PolymarketDataClientConfig {
            subscribe_new_markets,
            resolve_poll_enabled,
            ..Default::default()
        },
    )
}

fn create_test_data_client_with_config(
    addr: SocketAddr,
    config: PolymarketDataClientConfig,
) -> (
    PolymarketDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    // Use replace_ rather than set_ so this test can run on a thread that
    // already had a sender installed by another test in the same harness.
    replace_data_event_sender(tx);

    let base_url = format!("http://{addr}");
    let gamma = PolymarketGammaHttpClient::new(Some(base_url.clone()), 5, RetryConfig::default())
        .expect("gamma client");
    let clob_public = PolymarketClobPublicClient::new(Some(base_url.clone()), 5).expect("clob");
    let data_api = PolymarketDataApiHttpClient::new(Some(base_url.clone()), 5).expect("data_api");

    let ws = PolymarketMarketConnectionPool::new(
        Some(format!("ws://{addr}/ws/market")),
        config.subscribe_new_markets,
        TransportBackend::default(),
        config.ws_max_subscriptions,
    );

    let config = PolymarketDataClientConfig {
        base_url_http: Some(base_url.clone()),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        base_url_reference_prices: Some(format!("ws://{addr}/polybolt")),
        api_key: Some("fixture-key".into()),
        api_secret: Some("Zml4dHVyZS1zZWNyZXQ=".into()),
        passphrase: Some("fixture-passphrase".into()),
        base_url_gamma: Some(base_url.clone()),
        base_url_data_api: Some(base_url),
        ..config
    };

    let client = PolymarketDataClient::new(
        *POLYMARKET_CLIENT_ID,
        config,
        gamma,
        clob_public,
        data_api,
        ws,
    )
    .unwrap();

    (client, rx)
}

fn yes_instrument_id() -> InstrumentId {
    InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID_YES}.POLYMARKET").as_str())
}

#[derive(Clone, Copy)]
enum UnsupportedGenericSubscription {
    BookDepth,
}

async fn wait_for_market_payload_count(
    state: &TestServerState,
    expected: usize,
    empty_assets: bool,
    timeout: Duration,
) {
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .filter(|payload| {
                        payload
                            .get("assets_ids")
                            .and_then(Value::as_array)
                            .is_some_and(|ids| ids.is_empty() == empty_assets)
                    })
                    .count()
                    >= expected
            }
        },
        timeout,
    )
    .await;
}

async fn market_payload_count(state: &TestServerState, empty_assets: bool) -> usize {
    state
        .market_payloads
        .lock()
        .await
        .iter()
        .filter(|payload| {
            payload
                .get("assets_ids")
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.is_empty() == empty_assets)
        })
        .count()
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_fetches_fresh_definition() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr);

    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        yes_instrument_id(),
        None,
        None,
        Some(*POLYMARKET_CLIENT_ID),
        request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client
        .request_instrument(request)
        .expect("request_instrument");

    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;

    let publish_count = events
        .iter()
        .filter(|e| matches!(e, DataEvent::Data(NautilusData::Instrument(_))))
        .count();
    assert_eq!(
        publish_count, 1,
        "request_instrument must publish exactly one DataEvent::Data(NautilusData::Instrument(...)); events were: {events:?}"
    );

    let response_count = events
        .iter()
        .filter(|e| matches!(e, DataEvent::Response(DataResponse::Instrument(_))))
        .count();
    assert_eq!(
        response_count, 1,
        "request_instrument must also send a DataResponse::Instrument; events were: {events:?}"
    );

    let expected_description = "Fresh Gamma instrument definition";
    let mut updated_market = gamma_market_request_fixture();
    updated_market["question"] = Value::String(expected_description.to_string());
    *state.gamma_response.lock().await = Some(serde_json::json!([updated_market]));
    let second_request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            yes_instrument_id(),
            None,
            None,
            Some(*POLYMARKET_CLIENT_ID),
            second_request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("second request_instrument");

    let second_events = [
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("second instrument event timeout")
            .expect("second instrument event"),
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("second instrument response timeout")
            .expect("second instrument response"),
    ];

    assert_eq!(state.gamma_request_count.load(Ordering::Relaxed), 2);

    let response = second_events
        .iter()
        .find_map(|event| match event {
            DataEvent::Response(DataResponse::Instrument(response)) => Some(response),
            _ => None,
        })
        .expect("second instrument response");

    assert_eq!(response.correlation_id, second_request_id);
    assert_eq!(response.client_id, *POLYMARKET_CLIENT_ID);
    assert_eq!(response.instrument_id, yes_instrument_id());

    match &response.data {
        InstrumentAny::BinaryOption(instrument) => {
            assert_eq!(instrument.description, Some(expected_description.into()));
        }
        other => panic!("expected BinaryOption response, received {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_subscribe_instrument_does_not_replay_cached_definition() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx) = create_test_data_client(addr);
    let instrument_id = yes_instrument_id();

    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*POLYMARKET_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("prime cache");
    let prime_events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;
    assert_eq!(
        prime_events
            .iter()
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
            .count(),
        1,
    );

    client
        .subscribe_instrument(SubscribeInstrument::new(
            instrument_id,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe instrument");

    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    client
        .unsubscribe_instrument(&UnsubscribeInstrument::new(
            instrument_id,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe instrument");
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::book_depth(
    UnsupportedGenericSubscription::BookDepth,
    "Polymarket does not support OrderBookDepth subscriptions; use managed L2_MBP order book deltas"
)]
#[tokio::test]
async fn test_unsupported_generic_subscription_returns_exact_reason(
    #[case] subscription: UnsupportedGenericSubscription,
    #[case] expected: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, _rx) = create_test_data_client(addr);
    let instrument_id = yes_instrument_id();

    let result = match subscription {
        UnsupportedGenericSubscription::BookDepth => {
            client.subscribe_book_depth(SubscribeBookDepth::new(
                instrument_id,
                BookType::L2_MBP,
                Some(*POLYMARKET_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                NonZeroUsize::new(10),
                true,
                None,
                None,
            ))
        }
    };

    let error = result.expect_err("subscription should be unsupported");
    assert_eq!(error.to_string(), expected);
}

#[rstest]
#[tokio::test]
async fn test_instrument_status_and_close_subscriptions_are_accepted_without_position() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, _rx) = create_test_data_client(addr);
    let instrument_id = yes_instrument_id();

    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            instrument_id,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("instrument status subscription should establish resolution monitoring");
    client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            instrument_id,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("instrument close subscription should establish resolution monitoring");
}

#[rstest]
#[case::missing(yes_instrument_id(), "not found on Polymarket", 1)]
#[case::invalid_symbol(InstrumentId::from("INVALID.POLYMARKET"), "no '-' separator", 0)]
#[tokio::test]
async fn test_request_instrument_fails_for_missing_or_invalid_id(
    #[case] instrument_id: InstrumentId,
    #[case] reason: &str,
    #[case] gamma_requests: usize,
) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client(addr);
    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        None,
        request_id,
        UnixNanos::default(),
        None,
    );

    client
        .request_instrument(request)
        .expect("request_instrument");

    let failure = recv_request_failure(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.reason.contains(reason), "{}", failure.reason);
    assert_eq!(
        state.gamma_request_count.load(Ordering::Relaxed),
        gamma_requests
    );
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_bulk_request_publishes_definitions_only_when_unbounded(
    #[values(false, true)] bounded: bool,
) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state).await;
    let (client, mut rx) = create_test_data_client(addr);
    let request_id = UUID4::new();
    let start = bounded.then(|| nautilus_core::UnixNanos::default().to_datetime_utc());
    client
        .request_instruments(RequestInstruments::new(
            start,
            None,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            request_id,
            nautilus_core::UnixNanos::default(),
            None,
        ))
        .unwrap();

    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;

    let Some(DataEvent::Response(DataResponse::Instruments(response))) = events.last() else {
        panic!("expected instrument response");
    };

    assert_eq!(response.data.len(), 2);
    assert!(
        response
            .data
            .iter()
            .any(|instrument| instrument.id() == yes_instrument_id())
    );

    if bounded {
        assert_eq!(events.len(), 1);
    } else {
        assert_eq!(events.len(), 3);

        for (event, expected) in events.iter().zip(&response.data) {
            let DataEvent::Data(NautilusData::Instrument(instrument)) = event else {
                panic!("expected routed instrument before the reply");
            };

            assert!(instrument.same_definition(expected));
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_emits_response() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr);

    let instrument_request_id = UUID4::new();

    let instrument_request = RequestInstrument::new(
        yes_instrument_id(),
        None,
        None,
        Some(*POLYMARKET_CLIENT_ID),
        instrument_request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client
        .request_instrument(instrument_request)
        .expect("request_instrument");
    let _ =
        collect_data_events_until_response(&mut rx, instrument_request_id, Duration::from_secs(5))
            .await;

    *state.gamma_response.lock().await = Some(serde_json::json!([]));

    let request_id = UUID4::new();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*POLYMARKET_CLIENT_ID),
        None,
        request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client
        .request_instruments(request)
        .expect("request_instruments");

    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;

    let response_count = events
        .iter()
        .filter(|e| matches!(e, DataEvent::Response(DataResponse::Instruments(_))))
        .count();
    assert_eq!(
        response_count, 1,
        "request_instruments must send a DataResponse::Instruments; events were: {events:?}",
    );

    let publish_count = events
        .iter()
        .filter(|e| matches!(e, DataEvent::Data(NautilusData::Instrument(_))))
        .count();
    assert_eq!(
        publish_count, 0,
        "an empty REST response publishes no definitions",
    );

    let response = events
        .iter()
        .find_map(|event| match event {
            DataEvent::Response(DataResponse::Instruments(response)) => Some(response),
            _ => None,
        })
        .expect("instruments response");

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *POLYMARKET_CLIENT_ID);
    assert_eq!(response.venue, *POLYMARKET_VENUE);
    assert!(response.start.is_none());
    assert!(response.end.is_none());
    assert!(response.params.is_none());
    assert_eq!(
        response.data.len(),
        0,
        "request_instruments should return the fresh Gamma response instead of the cached instrument",
    );
}

#[rstest]
#[case("v1")]
#[case("v2")]
#[tokio::test]
async fn test_request_book_snapshot_returns_book_response(#[case] version: &str) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await =
        Some(serde_json::json!([gamma_market_for_protocol(version)]));
    let addr = start_mock_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr);

    let instrument_id = yes_instrument_id();

    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        None,
        request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client.request_instrument(request).expect("prime cache");
    let _prime_events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;

    let snapshot_request_id = UUID4::new();

    let snapshot_request = RequestBookSnapshot::new(
        instrument_id,
        Some(NonZeroUsize::new(10).unwrap()),
        Some(*POLYMARKET_CLIENT_ID),
        snapshot_request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client
        .request_book_snapshot(snapshot_request)
        .expect("request_book_snapshot");

    let events =
        collect_data_events_until_response(&mut rx, snapshot_request_id, Duration::from_secs(5))
            .await;
    let book_response_count = events
        .iter()
        .filter(|e| matches!(e, DataEvent::Response(DataResponse::Book(_))))
        .count();
    assert_eq!(
        book_response_count, 1,
        "request_book_snapshot must send a DataResponse::Book; events were: {events:?}",
    );
    assert_eq!(
        *state.book_queries.lock().await,
        vec![HashMap::from([(
            "token_id".into(),
            TEST_TOKEN_ID_YES.into()
        )])],
    );
}

#[rstest]
#[case("v1")]
#[case("v2")]
#[tokio::test]
async fn test_request_trades_returns_trades_response(#[case] version: &str) {
    let other_token = "0".repeat(76);
    let trades_fixture = serde_json::json!([
        {
            "token_id": TEST_TOKEN_ID_YES,
            "condition_id": TEST_CONDITION_ID,
            "side": "BUY",
            "price": 0.55,
            "size": 100.0,
            "timestamp": 1_710_000_000,
            "transaction_hash": "0xabc123def456789012345678901234567890abcdef1234567890abcdef123456",
            "proxy_wallet": "0x1111111111111111111111111111111111111111",
            "title": "GTA VI",
            "slug": "gta-vi"
        },
        {
            "token_id": other_token,
            "condition_id": TEST_CONDITION_ID,
            "side": "SELL",
            "price": 0.45,
            "size": 50.0,
            "timestamp": 1_710_000_010,
            "transaction_hash": "0xdef456789012345678901234567890abcdef1234567890abcdef123456789abc",
            "proxy_wallet": "0x2222222222222222222222222222222222222222",
            "title": "GTA VI",
            "slug": "gta-vi"
        },
        {
            "token_id": TEST_TOKEN_ID_YES,
            "condition_id": TEST_CONDITION_ID,
            "side": "SELL",
            "price": 0.53,
            "size": 25.0,
            "timestamp": 1_710_000_020,
            "transaction_hash": "0xfeedface789012345678901234567890abcdef1234567890abcdef123456beef",
            "proxy_wallet": "0x3333333333333333333333333333333333333333",
            "title": "GTA VI",
            "slug": "gta-vi"
        }
    ]);

    let state = TestServerState::default();
    *state.gamma_response.lock().await =
        Some(serde_json::json!([gamma_market_for_protocol(version)]));
    *state.trades_response.lock().await = Some(trades_fixture);
    let addr = start_mock_server(state).await;
    let (client, mut rx) = create_test_data_client(addr);

    let instrument_id = yes_instrument_id();

    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        None,
        request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client.request_instrument(request).expect("prime cache");
    let _prime_events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;

    let trades_request_id = UUID4::new();

    let trades_request = RequestTrades::new(
        instrument_id,
        None,
        None,
        Some(NonZeroUsize::new(50).unwrap()),
        Some(*POLYMARKET_CLIENT_ID),
        trades_request_id,
        nautilus_core::UnixNanos::default(),
        None,
    );

    client
        .request_trades(trades_request)
        .expect("request_trades");

    let events =
        collect_data_events_until_response(&mut rx, trades_request_id, Duration::from_secs(5))
            .await;

    let trades_response = events
        .iter()
        .find_map(|e| match e {
            DataEvent::Response(DataResponse::Trades(r)) => Some(r),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected DataResponse::Trades; events were: {events:?}"));

    assert_eq!(
        trades_response.instrument_ids,
        vec![instrument_id],
        "response must carry the requested instrument_id",
    );
    assert_eq!(
        trades_response.data.len(),
        2,
        "response must contain exactly the two trades for the requested token",
    );
    let prices: Vec<f64> = trades_response
        .data
        .iter()
        .map(|t| t.price.as_f64())
        .collect();
    assert!(
        prices.contains(&0.55),
        "response missing 0.55 trade: {prices:?}"
    );
    assert!(
        prices.contains(&0.53),
        "response missing 0.53 trade: {prices:?}"
    );
    assert!(
        !prices.contains(&0.45),
        "response leaked sibling-token trade: {prices:?}",
    );
}

#[rstest]
#[case::instruments(DataRequestKind::Instruments, "HTTP error 400")]
#[case::instrument(DataRequestKind::Instrument, "HTTP error 400")]
#[case::book_snapshot(DataRequestKind::BookSnapshot, "HTTP error 400")]
#[case::trades(DataRequestKind::Trades, "HTTP error 500")]
#[tokio::test]
async fn test_http_error_completes_data_request(
    #[case] kind: DataRequestKind,
    #[case] reason: &str,
) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client(addr);
    prime_request_instrument(&client, &mut rx).await;
    state.reject_data_requests.store(true, Ordering::Relaxed);

    let request_id = UUID4::new();
    kind.submit(&client, request_id).unwrap();
    let failure = recv_request_failure(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.reason.contains(reason), "{}", failure.reason);
    assert_eq!(
        state.trades_request_count.load(Ordering::Relaxed),
        usize::from(matches!(kind, DataRequestKind::Trades))
    );
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::resolve(DataRequestKind::Resolve, "resolve request")]
#[case::instruments(DataRequestKind::Instruments, "instruments request")]
#[case::instrument(DataRequestKind::Instrument, "instrument request")]
#[case::book_snapshot(DataRequestKind::BookSnapshot, "book snapshot request")]
#[case::trades(DataRequestKind::Trades, "trade request")]
#[tokio::test]
async fn test_disconnect_completes_in_flight_data_request(
    #[case] kind: DataRequestKind,
    #[case] description: &str,
) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client(addr);
    prime_request_instrument(&client, &mut rx).await;

    let gamma_requests = state.gamma_request_count.load(Ordering::Relaxed);
    let _gamma_response = state.gamma_response.lock().await;
    let _book_response = state.book_response.lock().await;
    let _trades_response = state.trades_response.lock().await;
    let request_id = UUID4::new();
    kind.submit(&client, request_id).unwrap();

    wait_until_async(
        || async {
            state.gamma_request_count.load(Ordering::Relaxed) > gamma_requests
                || !state.book_queries.lock().await.is_empty()
                || state.trades_request_count.load(Ordering::Relaxed) > 0
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
    let failure = recv_request_failure(&mut rx, request_id).await;
    let rejected = kind.submit(&client, UUID4::new()).unwrap_err();

    assert_eq!(
        failure.reason,
        format!("Polymarket {description} cancelled")
    );
    assert_eq!(rejected.to_string(), "task group admission is closed");
    assert!(rx.try_recv().is_err());
}

#[derive(Clone, Copy)]
enum DataRequestKind {
    Resolve,
    Instruments,
    Instrument,
    BookSnapshot,
    Trades,
}

impl DataRequestKind {
    fn submit(self, client: &PolymarketDataClient, request_id: UUID4) -> anyhow::Result<()> {
        let instrument_id = yes_instrument_id();
        let client_id = Some(*POLYMARKET_CLIENT_ID);
        let ts_init = UnixNanos::default();

        match self {
            Self::Resolve => {
                let data_type = DataType::new("PolymarketResolveRequest", None, None);
                let params =
                    Params::new([("condition_ids".to_string(), json!([TEST_CONDITION_ID]))].into());
                client.request_data(RequestCustomData::new(
                    *POLYMARKET_CLIENT_ID,
                    data_type,
                    None,
                    None,
                    None,
                    request_id,
                    ts_init,
                    Some(params),
                ))
            }
            Self::Instruments => client.request_instruments(RequestInstruments::new(
                None, None, client_id, None, request_id, ts_init, None,
            )),
            Self::Instrument => client.request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                client_id,
                request_id,
                ts_init,
                None,
            )),
            Self::BookSnapshot => client.request_book_snapshot(RequestBookSnapshot::new(
                instrument_id,
                None,
                client_id,
                request_id,
                ts_init,
                None,
            )),
            Self::Trades => client.request_trades(RequestTrades::new(
                instrument_id,
                None,
                None,
                None,
                client_id,
                request_id,
                ts_init,
                None,
            )),
        }
    }
}

async fn prime_request_instrument(
    client: &PolymarketDataClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let request_id = UUID4::new();
    DataRequestKind::Instrument
        .submit(client, request_id)
        .unwrap();
    collect_data_events_until_response(rx, request_id, Duration::from_secs(5)).await;
}

async fn recv_request_failure(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    request_id: UUID4,
) -> DataRequestFailed {
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("request must complete")
        .expect("data channel must remain open");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected request failure, was {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(failure.response.is_none());
    failure
}

#[rstest]
#[tokio::test]
async fn test_request_trades_emits_one_empty_response_for_empty_result() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    *state.trades_response.lock().await = Some(serde_json::json!([]));
    let addr = start_mock_server(state).await;
    let (client, mut rx) = create_test_data_client(addr);
    let instrument_id = yes_instrument_id();

    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("prime cache");
    let _prime_events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;

    let trades_request_id = UUID4::new();
    client
        .request_trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(*POLYMARKET_CLIENT_ID),
            trades_request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades");

    let events =
        collect_data_events_until_response(&mut rx, trades_request_id, Duration::from_secs(5))
            .await;

    let trades_responses = events
        .iter()
        .filter_map(|event| match event {
            DataEvent::Response(DataResponse::Trades(response))
                if response.correlation_id == trades_request_id =>
            {
                Some(response)
            }
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(
        trades_responses.len(),
        1,
        "an empty Data API result must emit exactly one correlated trades response; events were: {events:?}",
    );
    assert_eq!(trades_responses[0].instrument_ids, vec![instrument_id]);
    assert!(trades_responses[0].data.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_stop_reconnect_recreates_market_message_receiver() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx) = create_test_data_client(addr);

    client.connect().await.expect("connect #1");
    client.stop().expect("stop");
    client.connect().await.expect("connect #2");
    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case("v1")]
#[case("v2")]
#[tokio::test]
async fn test_cached_resolution_subscription_replays_after_disconnect_reconnect(
    #[case] version: &str,
) {
    let state = TestServerState::default();
    *state.gamma_response.lock().await =
        Some(serde_json::json!([gamma_market_for_protocol(version)]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx) = create_test_data_client_with_resolution_options(addr, true, false);
    let instrument_id = yes_instrument_id();

    client.connect().await.expect("connect #1");
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            instrument_id,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe instrument status");
    client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            instrument_id,
            Some(*POLYMARKET_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe instrument close");
    wait_for_market_payload_count(&state, 1, false, Duration::from_secs(5)).await;

    client.disconnect().await.expect("disconnect #1");
    client.connect().await.expect("connect #2");
    wait_for_market_payload_count(&state, 2, false, Duration::from_secs(5)).await;

    let asset_payloads = state
        .market_payloads
        .lock()
        .await
        .iter()
        .filter_map(|payload| {
            payload
                .get("assets_ids")
                .and_then(Value::as_array)
                .filter(|ids| !ids.is_empty())
                .cloned()
        })
        .collect::<Vec<_>>();

    let expected_assets = vec![Value::String(TEST_TOKEN_ID_YES.to_string())];

    client.disconnect().await.expect("disconnect #2");

    assert_eq!(
        asset_payloads,
        vec![expected_assets.clone(), expected_assets]
    );
}

#[rstest]
#[tokio::test]
async fn test_reset_reconnect_does_not_replay_stale_market_subscriptions() {
    let state = TestServerState::default();
    *state.gamma_response.lock().await = Some(serde_json::json!([gamma_market_request_fixture()]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client_with_new_markets(addr, true);
    let instrument_id = yes_instrument_id();

    let prime_1_request_id = UUID4::new();

    let prime_1 = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*POLYMARKET_CLIENT_ID),
        prime_1_request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instrument(prime_1).expect("prime cache #1");
    let _ = collect_data_events_until_response(&mut rx, prime_1_request_id, Duration::from_secs(5))
        .await;

    client.connect().await.expect("connect #1");

    let sub_1 = SubscribeQuotes::new(
        instrument_id,
        Some(*POLYMARKET_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_quotes(sub_1).expect("subscribe quotes #1");

    wait_for_market_payload_count(&state, 1, false, Duration::from_secs(5)).await;

    client.reset().expect("reset");
    client.connect().await.expect("connect #2");

    wait_for_market_payload_count(&state, 2, true, Duration::from_secs(5)).await;
    let replay_count = market_payload_count(&state, false).await;
    assert_eq!(
        replay_count, 1,
        "reset + reconnect must not replay stale market subscriptions, saw {replay_count} payload(s)",
    );

    let prime_2_request_id = UUID4::new();

    let prime_2 = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*POLYMARKET_CLIENT_ID),
        prime_2_request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instrument(prime_2).expect("prime cache #2");
    let _ = collect_data_events_until_response(&mut rx, prime_2_request_id, Duration::from_secs(5))
        .await;

    let sub_2 = SubscribeQuotes::new(
        instrument_id,
        Some(*POLYMARKET_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_quotes(sub_2).expect("subscribe quotes #2");

    wait_for_market_payload_count(&state, 2, false, Duration::from_secs(5)).await;

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_quote_list_admits_both_tokens_through_debounced_gamma_loader() {
    let state = TestServerState::default();
    let market = gamma_market_request_fixture();
    let tokens: Vec<String> =
        serde_json::from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
    assert_eq!(tokens.len(), 2);
    let ids: Vec<_> = tokens
        .iter()
        .map(|token| InstrumentId::from(format!("{TEST_CONDITION_ID}-{token}.POLYMARKET").as_str()))
        .collect();
    *state.gamma_response.lock().await = Some(json!([market]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _data_rx) = create_test_data_client(addr);
    client.connect().await.unwrap();

    let command = SubscribeQuotes::new(
        ids,
        Some(*POLYMARKET_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::from(17),
        Some(UUID4::new()),
        None,
    );

    client.subscribe_quotes(command.clone()).unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            let tokens = tokens.clone();

            async move {
                let payloads = state.market_payloads.lock().await;
                tokens.iter().all(|token| {
                    payloads.iter().any(|payload| {
                        payload["assets_ids"]
                            .as_array()
                            .is_some_and(|ids| ids.contains(&json!(token)))
                    })
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(state.gamma_request_count.load(Ordering::Relaxed), 1);

    client
        .subscribe_trades(SubscribeTrades::new(
            command.instrument_ids[0],
            command.client_id,
            command.venue,
            UUID4::new(),
            UnixNanos::from(19),
            None,
            None,
        ))
        .unwrap();

    let release = UnsubscribeQuotes::new(
        command.instrument_ids,
        command.client_id,
        command.venue,
        UUID4::new(),
        UnixNanos::from(23),
        command.correlation_id,
        command.params,
    );

    client.unsubscribe_quotes(&release).unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            let tokens = tokens.clone();

            async move {
                let payloads = state.market_payloads.lock().await;
                tokens[1..].iter().all(|token| {
                    payloads.iter().any(|payload| {
                        payload["operation"] == "unsubscribe"
                            && payload["assets_ids"]
                                .as_array()
                                .is_some_and(|ids| ids.contains(&json!(token)))
                    })
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let released: Vec<_> = state
        .market_payloads
        .lock()
        .await
        .iter()
        .filter(|payload| payload["operation"] == "unsubscribe")
        .flat_map(|payload| payload["assets_ids"].as_array().unwrap().clone())
        .collect();
    assert_eq!(released, vec![json!(tokens[1])]);
    client
        .unsubscribe_trades(&UnsubscribeTrades::new(
            release.instrument_ids[0],
            release.client_id,
            release.venue,
            UUID4::new(),
            UnixNanos::from(29),
            None,
            None,
        ))
        .unwrap();
    client.disconnect().await.unwrap();
    assert!(client.is_disconnected());
}

mod subscriptions {
    use nautilus_model::{
        enums::{InstrumentCloseType, MarketStatusAction},
        instruments::Instrument,
    };

    use super::*;

    #[rstest]
    #[case::deadline(1, true, false, true)]
    #[case::disabled(0, false, false, true)]
    #[case::received(1, false, true, true)]
    #[case::auto_load(1, true, false, false)]
    #[case::auto_load_disabled(0, false, false, false)]
    #[tokio::test]
    async fn fresh_book_subscription_recovers_a_missing_snapshot(
        #[case] timeout_secs: u64,
        #[case] recovers: bool,
        #[case] received: bool,
        #[case] cached: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(json!([gamma_market_request_fixture()]));

        if received {
            let mut snapshot = load_json("ws_market_book_msg.json");
            snapshot["asset_id"] = TEST_TOKEN_ID_YES.into();
            snapshot["market"] = TEST_CONDITION_ID.into();
            *state.market_snapshot.lock().await = Some(snapshot);
        }

        let addr = start_mock_server(state.clone()).await;

        let (mut client, mut rx) = create_test_data_client_with_config(
            addr,
            PolymarketDataClientConfig {
                book_snapshot_timeout_secs: timeout_secs,
                auto_load_debounce_ms: 1,
                resolve_poll_enabled: false,
                ..Default::default()
            },
        );

        client.connect().await.unwrap();
        if cached {
            prime_instrument(&client, &mut rx, yes_instrument_id()).await;
        }

        subscribe_book(&mut client, yes_instrument_id());
        wait_for_market_payload_count(&state, 1, false, Duration::from_secs(3)).await;

        if received {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let DataEvent::Data(NautilusData::BookDeltas(deltas)) =
                        rx.recv().await.unwrap()
                    {
                        assert_eq!(deltas.instrument_id, yes_instrument_id());
                        break;
                    }
                }
            })
            .await
            .unwrap();
        }

        if recovers {
            wait_for_market_payload_count(&state, 3, false, Duration::from_secs(3)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }

        let payloads = state.market_payloads.lock().await.clone();
        client.disconnect().await.unwrap();
        let operations = payloads
            .iter()
            .map(|p| p["operation"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            operations,
            if recovers {
                vec![None, Some("unsubscribe"), Some("subscribe")]
            } else {
                vec![None]
            }
        );
        assert!(
            payloads
                .iter()
                .all(|p| p["assets_ids"] == json!([TEST_TOKEN_ID_YES]))
        );
    }

    #[rstest]
    #[case::fresh_token(false)]
    #[case::open_token(true)]
    #[tokio::test]
    async fn book_delta_subscription_cycles_only_an_open_token(#[case] quotes_first: bool) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(json!([gamma_market_request_fixture()]));
        let addr = start_mock_server(state.clone()).await;

        let (mut client, mut rx) = create_test_data_client_with_config(
            addr,
            PolymarketDataClientConfig {
                resolve_poll_enabled: false,
                ..Default::default()
            },
        );

        client.connect().await.unwrap();
        prime_instrument(&client, &mut rx, yes_instrument_id()).await;
        if quotes_first {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    yes_instrument_id(),
                    Some(*POLYMARKET_CLIENT_ID),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
            wait_for_market_payload_count(&state, 1, false, Duration::from_secs(3)).await;
        }

        subscribe_book(&mut client, yes_instrument_id());

        let expected = if quotes_first { 3 } else { 1 };
        wait_for_market_payload_count(&state, expected, false, Duration::from_secs(3)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let payloads = state.market_payloads.lock().await.clone();
        client.disconnect().await.unwrap();
        let operations = payloads
            .iter()
            .map(|p| p["operation"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            operations,
            if quotes_first {
                vec![None, Some("unsubscribe"), Some("subscribe")]
            } else {
                vec![None]
            }
        );
        assert!(
            payloads
                .iter()
                .all(|p| p["assets_ids"] == json!([TEST_TOKEN_ID_YES]))
        );
    }

    #[rstest]
    #[case::before_fetch(false)]
    #[case::during_fetch(true)]
    #[tokio::test]
    async fn resolution_subscription_resumes_after_reconnect(#[case] during_fetch: bool) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let state = TestServerState::default();
        let mut resolved = gamma_market_request_fixture();
        resolved["closed"] = true.into();
        resolved["outcomePrices"] = json!("[\"1\",\"0\"]");

        if during_fetch {
            state.gamma_replies.lock().await.push_back((
                json!([gamma_market_request_fixture()]),
                Some(release.clone()),
            ));
        }

        state
            .gamma_replies
            .lock()
            .await
            .push_back((json!([resolved]), None));
        let addr = start_mock_server(state.clone()).await;

        let (mut client, mut rx) = create_test_data_client_with_config(
            addr,
            PolymarketDataClientConfig {
                resolve_poll_enabled: false,
                auto_load_debounce_ms: if during_fetch { 0 } else { 10_000 },
                ..Default::default()
            },
        );

        client.connect().await.unwrap();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                yes_instrument_id(),
                Some(*POLYMARKET_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        client
            .subscribe_instrument_close(SubscribeInstrumentClose::new(
                yes_instrument_id(),
                Some(*POLYMARKET_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();

        if during_fetch {
            wait_until_async(
                || async { state.gamma_request_count.load(Ordering::Relaxed) == 1 },
                Duration::from_secs(3),
            )
            .await;
        }

        client.disconnect().await.unwrap();
        release.add_permits(1);
        // Retained intents resume with the original debounce after reconnect
        client.connect().await.unwrap();
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = rx.recv().await.unwrap();
                let closes = matches!(event, DataEvent::Data(NautilusData::InstrumentClose(_)));
                events.push(event);

                if closes {
                    break;
                }
            }
        })
        .await
        .unwrap();

        client.disconnect().await.unwrap();
        events.extend(std::iter::from_fn(|| rx.try_recv().ok()));

        let statuses = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => Some(status),
                _ => None,
            })
            .collect::<Vec<_>>();

        let closes = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentClose(close)) => Some(close),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].instrument_id, yes_instrument_id());
        assert_eq!(statuses[0].action, MarketStatusAction::Close);
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].instrument_id, yes_instrument_id());
        assert_eq!(
            closes[0].close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(closes[0].close_type, InstrumentCloseType::ContractExpired);
    }

    #[rstest]
    #[tokio::test]
    async fn pool_assigns_distinct_endpoint_sinks_and_handles_before_connect() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(json!([gamma_market_request_fixture()]));
        let addr = start_mock_server(state).await;
        let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
        replace_system_event_sender(system_tx);
        let registry = SocketReconnectRegistry::default();

        let (mut client, mut rx) = registry.scope(|| {
            create_test_data_client_with_config(
                addr,
                PolymarketDataClientConfig {
                    subscribe_new_markets: true,
                    ws_max_subscriptions: 1,
                    resolve_poll_enabled: false,
                    ..Default::default()
                },
            )
        });

        client.connect().await.unwrap();
        let market = gamma_market_request_fixture();
        let tokens: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        for token in tokens {
            let instrument_id =
                InstrumentId::from(format!("{TEST_CONDITION_ID}-{token}.POLYMARKET").as_str());
            prime_instrument(&client, &mut rx, instrument_id).await;
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(*POLYMARKET_CLIENT_ID),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .unwrap();
        }

        let mut connected = Vec::new();
        while connected.len() < 2 {
            let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
                .await
                .expect("wait for socket state event")
                .expect("system event channel closed");
            let SystemEvent::SocketState(change) = event;
            if change.state == SocketState::Connected {
                connected.push(change.endpoint);
            }
        }

        connected.sort_unstable();

        assert_eq!(
            connected,
            vec![
                ustr::Ustr::from("polymarket-market-streams"),
                ustr::Ustr::from("polymarket-market-streams-1"),
            ],
        );
        let client_id = *POLYMARKET_CLIENT_ID;
        // Connected is published before the reconnect handle is registered
        wait_until_async(
            || async {
                registry
                    .handle(client_id, ustr::Ustr::from("polymarket-market-streams"))
                    .is_some()
                    && registry
                        .handle(client_id, ustr::Ustr::from("polymarket-market-streams-1"))
                        .is_some()
            },
            Duration::from_secs(2),
        )
        .await;

        let primary = registry
            .handle(client_id, ustr::Ustr::from("polymarket-market-streams"))
            .expect("primary reconnect handle should be registered");
        let secondary = registry
            .handle(client_id, ustr::Ustr::from("polymarket-market-streams-1"))
            .expect("secondary reconnect handle should be registered");
        assert_eq!(
            primary.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted,
        );
        let event = system_rx
            .try_recv()
            .expect("selected shard should report reconnect state");
        let SystemEvent::SocketState(change) = event;
        assert_eq!(change.client_id, client_id);
        assert_eq!(
            change.endpoint,
            ustr::Ustr::from("polymarket-market-streams")
        );
        assert_eq!(change.state, SocketState::Disconnected);
        assert_eq!(
            secondary.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted,
        );

        client.disconnect().await.unwrap();
        assert!(
            registry
                .handle(client_id, ustr::Ustr::from("polymarket-market-streams"))
                .is_none()
        );
        assert!(
            registry
                .handle(client_id, ustr::Ustr::from("polymarket-market-streams-1"))
                .is_none()
        );
    }

    fn subscribe_book(client: &mut PolymarketDataClient, instrument_id: InstrumentId) {
        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id,
                BookType::L2_MBP,
                Some(*POLYMARKET_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                true,
                None,
                None,
            ))
            .unwrap();
    }

    async fn prime_instrument(
        client: &PolymarketDataClient,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        instrument_id: InstrumentId,
    ) {
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(*POLYMARKET_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let events =
            collect_data_events_until_response(rx, request_id, Duration::from_secs(5)).await;
        assert!(events.iter().any(|event| matches!(event, DataEvent::Data(NautilusData::Instrument(instrument)) if instrument.id() == instrument_id)));
    }
}
